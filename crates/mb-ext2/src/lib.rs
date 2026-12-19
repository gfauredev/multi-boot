//! Formats an ext2 file system: what live Linux systems mount as their
//! persistence volume (casper's `casper-rw`, live-boot's `persistence`,
//! archiso's `cow_label`). Pure Rust, so the host tool can make one on any
//! OS.
//!
//! The layout is mke2fs's for ext2 without its optional features: 4 KiB
//! blocks, 32768 blocks per group, 256-byte inodes, one inode per 16 KiB,
//! backup superblocks in groups 0, 1 and powers of 3, 5 and 7
//! (`sparse_super`), directory entries with file types (`filetype`),
//! `large_file`. The root holds `lost+found` and the given small files.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use mb_blockdev::{BlockDevice, ReadAt};

const BLOCK: u64 = 4096;
const BLOCKS_PER_GROUP: u64 = 32768;
const INODE_SIZE: u64 = 256;
const BYTES_PER_INODE: u64 = 16384;
const FIRST_INO: u32 = 11;
const ROOT_INO: u32 = 2;
/// Files: direct blocks only.
pub const MAX_FILE: usize = 12 * BLOCK as usize;
/// Smallest volume: 8 MiB.
pub const MIN_SIZE: u64 = 8 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Io(mb_blockdev::Error),
    Invalid(&'static str),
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
            Error::Invalid(s) => f.write_str(s),
        }
    }
}

impl core::error::Error for Error {}

pub type Result<T, E = Error> = core::result::Result<T, E>;

#[derive(Debug, Clone, Default)]
pub struct FormatOptions<'a> {
    /// Volume label, at most 16 bytes.
    pub label: &'a str,
    pub uuid: [u8; 16],
    /// Creation time (Unix seconds).
    pub timestamp: u32,
    /// Files in the root directory: (name, content of at most
    /// [`MAX_FILE`] bytes).
    pub files: &'a [(&'a str, &'a [u8])],
}

/// Whether group `g` holds a backup superblock (`sparse_super`).
fn has_super(g: u64) -> bool {
    if g <= 1 {
        return true;
    }
    [3u64, 5, 7].iter().any(|&b| {
        let mut p = b;
        while p < g {
            p *= b;
        }
        p == g
    })
}

struct Geometry {
    blocks: u64,
    groups: u64,
    inodes_per_group: u64,
    itable_blocks: u64,
    gdt_blocks: u64,
}

impl Geometry {
    fn new(size: u64) -> Result<Self> {
        let mut blocks = size / BLOCK;
        loop {
            let groups = blocks.div_ceil(BLOCKS_PER_GROUP);
            let inodes = (blocks * BLOCK / BYTES_PER_INODE).max(64);
            let per_block = BLOCK / INODE_SIZE;
            let ipg = inodes
                .div_ceil(groups)
                .div_ceil(per_block)
                .saturating_mul(per_block)
                .clamp(per_block, BLOCKS_PER_GROUP);
            let g = Geometry {
                blocks,
                groups,
                inodes_per_group: ipg,
                itable_blocks: ipg * INODE_SIZE / BLOCK,
                gdt_blocks: (groups * 32).div_ceil(BLOCK),
            };
            // A last group too small for its own metadata is dropped.
            let last = blocks - (groups - 1) * BLOCKS_PER_GROUP;
            if groups > 1 && last < g.overhead(groups - 1) + 64 {
                blocks -= last;
                continue;
            }
            if g.overhead(0) + 64 > blocks.min(BLOCKS_PER_GROUP) {
                return Err(Error::Invalid("volume too small"));
            }
            return Ok(g);
        }
    }
    fn group_blocks(&self, g: u64) -> u64 {
        (self.blocks - g * BLOCKS_PER_GROUP).min(BLOCKS_PER_GROUP)
    }
    /// Superblock and descriptors (if any), bitmaps, inode table.
    fn overhead(&self, g: u64) -> u64 {
        self.meta_start(g) - g * BLOCKS_PER_GROUP + 2 + self.itable_blocks
    }
    /// First block after the superblock copy and descriptors.
    fn meta_start(&self, g: u64) -> u64 {
        g * BLOCKS_PER_GROUP + if has_super(g) { 1 + self.gdt_blocks } else { 0 }
    }
    fn block_bitmap(&self, g: u64) -> u64 {
        self.meta_start(g)
    }
    fn inode_bitmap(&self, g: u64) -> u64 {
        self.meta_start(g) + 1
    }
    fn inode_table(&self, g: u64) -> u64 {
        self.meta_start(g) + 2
    }
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// An inode (256 bytes).
fn inode(mode: u16, size: u64, links: u16, blocks: &[u32], time: u32) -> Vec<u8> {
    let mut i = vec![0u8; INODE_SIZE as usize];
    put16(&mut i, 0, mode);
    put32(&mut i, 4, size as u32);
    for o in [8, 12, 16] {
        put32(&mut i, o, time);
    }
    put16(&mut i, 26, links);
    put32(&mut i, 28, (blocks.len() as u64 * BLOCK / 512) as u32);
    for (k, &b) in blocks.iter().enumerate() {
        put32(&mut i, 40 + 4 * k, b);
    }
    put32(&mut i, 108, (size >> 32) as u32);
    put16(&mut i, 128, 32); // i_extra_isize
    i
}

/// Directory block with `entries` (inode, type, name); the last entry
/// takes the rest of the block.
fn dir_block(entries: &[(u32, u8, &[u8])]) -> Vec<u8> {
    let mut b = vec![0u8; BLOCK as usize];
    let mut pos = 0usize;
    for (k, &(ino, ty, name)) in entries.iter().enumerate() {
        let len = (8 + name.len()).div_ceil(4) * 4;
        let rec = if k + 1 == entries.len() {
            BLOCK as usize - pos
        } else {
            len
        };
        put32(&mut b, pos, ino);
        put16(&mut b, pos + 4, rec as u16);
        b[pos + 6] = name.len() as u8;
        b[pos + 7] = ty;
        b[pos + 8..pos + 8 + name.len()].copy_from_slice(name);
        pos += rec;
    }
    b
}

/// Formats `dev` (its whole size, rounded down to 4 KiB blocks).
pub fn format(dev: &mut impl BlockDevice, o: &FormatOptions) -> Result<()> {
    let size = dev.size();
    if size < MIN_SIZE {
        return Err(Error::Invalid("volume too small (at least 8 MiB)"));
    }
    if o.label.len() > 16 {
        return Err(Error::Invalid("label longer than 16 bytes"));
    }
    for (i, (name, data)) in o.files.iter().enumerate() {
        if name.is_empty()
            || name.len() > 255
            || name.contains('/')
            || name.contains('\0')
            || *name == "."
            || *name == ".."
            || *name == "lost+found"
        {
            return Err(Error::Invalid("invalid file name"));
        }
        if o.files[..i].iter().any(|(prev, _)| prev == name) {
            return Err(Error::Invalid("duplicate file name"));
        }
        if data.len() > MAX_FILE {
            return Err(Error::Invalid("file too large"));
        }
    }
    let g = Geometry::new(size)?;
    let total_blocks32 = u32::try_from(g.blocks).map_err(|_| Error::Invalid("volume too large"))?;
    if g.groups > u64::from(u16::MAX) {
        return Err(Error::Invalid("volume too large"));
    }
    let used_inodes = u64::from(FIRST_INO)
        .checked_add(o.files.len() as u64)
        .ok_or(Error::Invalid("too many files"))?;
    if used_inodes > g.inodes_per_group {
        return Err(Error::Invalid("too many files"));
    }
    let used_inodes = used_inodes as u32;
    let mut root_entries_bytes: usize = [b"." as &[u8], b"..", b"lost+found"]
        .iter()
        .map(|n| (8 + n.len()).div_ceil(4) * 4)
        .sum();
    for (name, _) in o.files {
        root_entries_bytes = root_entries_bytes
            .checked_add((8 + name.len()).div_ceil(4) * 4)
            .ok_or(Error::Invalid("too many files"))?;
    }
    if root_entries_bytes > BLOCK as usize {
        return Err(Error::Invalid("too many files"));
    }
    let t = o.timestamp;

    // Data blocks, from the start of group 0's data area: root directory,
    // lost+found (4 blocks), then the files.
    let mut next = g.inode_table(0) + g.itable_blocks;
    let mut alloc = |n: u64| -> Vec<u32> {
        let v = (next..next + n).map(|b| b as u32).collect();
        next += n;
        v
    };
    let root_blocks = alloc(1);
    let lf_blocks = alloc(4);
    let file_blocks: Vec<Vec<u32>> = o
        .files
        .iter()
        .map(|(_, d)| alloc((d.len() as u64).div_ceil(BLOCK)))
        .collect();
    let data_end = next;
    if data_end > g.group_blocks(0) {
        return Err(Error::Invalid("volume too small"));
    }

    // Zeroed metadata: inode tables (the files' blocks are written below).
    let zero = vec![0u8; (64 * BLOCK) as usize];
    for grp in 0..g.groups {
        let mut b = g.inode_table(grp);
        let end = b + g.itable_blocks;
        while b < end {
            let n = (end - b).min(64);
            dev.write_at(b * BLOCK, &zero[..(n * BLOCK) as usize])?;
            b += n;
        }
    }
    dev.write_at(0, &zero[..BLOCK as usize])?;

    // Inodes of group 0.
    let itable = g.inode_table(0) * BLOCK;
    let ino_at = |ino: u32| itable + u64::from(ino - 1) * INODE_SIZE;
    dev.write_at(ino_at(ROOT_INO), &inode(0o40755, BLOCK, 3, &root_blocks, t))?;
    dev.write_at(
        ino_at(FIRST_INO),
        &inode(0o40700, 4 * BLOCK, 2, &lf_blocks, t),
    )?;
    let mut root_entries: Vec<(u32, u8, &[u8])> = vec![
        (ROOT_INO, 2, b"."),
        (ROOT_INO, 2, b".."),
        (FIRST_INO, 2, b"lost+found"),
    ];
    for (k, ((name, data), blocks)) in o.files.iter().zip(&file_blocks).enumerate() {
        let ino = FIRST_INO + 1 + k as u32;
        dev.write_at(
            ino_at(ino),
            &inode(0o100644, data.len() as u64, 1, blocks, t),
        )?;
        let mut content = data.to_vec();
        content.resize(blocks.len() * BLOCK as usize, 0);
        if let Some(&first) = blocks.first() {
            dev.write_at(u64::from(first) * BLOCK, &content)?;
        }
        root_entries.push((ino, 1, name.as_bytes()));
    }
    dev.write_at(u64::from(root_blocks[0]) * BLOCK, &dir_block(&root_entries))?;
    dev.write_at(
        u64::from(lf_blocks[0]) * BLOCK,
        &dir_block(&[(FIRST_INO, 2, b"."), (ROOT_INO, 2, b"..")]),
    )?;
    for &b in &lf_blocks[1..] {
        dev.write_at(u64::from(b) * BLOCK, &dir_block(&[(0, 0, b"")]))?;
    }

    // Bitmaps and group descriptors.
    let mut gdt = vec![0u8; (g.gdt_blocks * BLOCK) as usize];
    let (mut free_blocks, mut free_inodes) = (0u64, 0u64);
    for grp in 0..g.groups {
        let start = grp * BLOCKS_PER_GROUP;
        let used_to = if grp == 0 {
            data_end
        } else {
            start + g.overhead(grp)
        };
        let gb = g.group_blocks(grp);
        let mut bm = vec![0u8; BLOCK as usize];
        for bit in (0..used_to - start).chain(gb..BLOCKS_PER_GROUP) {
            bm[(bit / 8) as usize] |= 1 << (bit % 8);
        }
        dev.write_at(g.block_bitmap(grp) * BLOCK, &bm)?;
        let used_i = if grp == 0 { u64::from(used_inodes) } else { 0 };
        let mut im = vec![0u8; BLOCK as usize];
        for bit in (0..used_i).chain(g.inodes_per_group..BLOCK * 8) {
            im[(bit / 8) as usize] |= 1 << (bit % 8);
        }
        dev.write_at(g.inode_bitmap(grp) * BLOCK, &im)?;
        let fb = gb - (used_to - start);
        let fi = g.inodes_per_group - used_i;
        free_blocks += fb;
        free_inodes += fi;
        let d = &mut gdt[(grp * 32) as usize..(grp * 32 + 32) as usize];
        put32(d, 0, g.block_bitmap(grp) as u32);
        put32(d, 4, g.inode_bitmap(grp) as u32);
        put32(d, 8, g.inode_table(grp) as u32);
        put16(d, 12, fb as u16);
        put16(d, 14, fi as u16);
        put16(d, 16, if grp == 0 { 2 } else { 0 });
    }

    // Superblock, and its backups (backups first, primary last after flush).
    let mut sb = vec![0u8; 1024];
    put32(&mut sb, 0, (g.inodes_per_group * g.groups) as u32);
    put32(&mut sb, 4, total_blocks32);
    put32(&mut sb, 12, free_blocks as u32);
    put32(&mut sb, 16, free_inodes as u32);
    put32(&mut sb, 20, 0); // first data block
    put32(&mut sb, 24, 2); // 4 KiB blocks
    put32(&mut sb, 28, 2);
    put32(&mut sb, 32, BLOCKS_PER_GROUP as u32);
    put32(&mut sb, 36, BLOCKS_PER_GROUP as u32);
    put32(&mut sb, 40, g.inodes_per_group as u32);
    put32(&mut sb, 48, t); // write time
    put16(&mut sb, 54, 0xFFFF); // max mount count: -1
    put16(&mut sb, 56, 0xEF53);
    put16(&mut sb, 58, 1); // clean
    put16(&mut sb, 60, 1); // errors: continue
    put32(&mut sb, 64, t); // last check
    put32(&mut sb, 76, 1); // dynamic revision
    put32(&mut sb, 84, FIRST_INO);
    put16(&mut sb, 88, INODE_SIZE as u16);
    put32(&mut sb, 96, 0x0002); // incompat: filetype
    put32(&mut sb, 100, 0x0001 | 0x0002); // ro_compat: sparse_super, large_file
    sb[104..120].copy_from_slice(&o.uuid);
    sb[120..120 + o.label.len()].copy_from_slice(o.label.as_bytes());
    put32(&mut sb, 264, t); // mkfs time
    put16(&mut sb, 0x15C, 32); // min extra isize
    put16(&mut sb, 0x15E, 32); // want extra isize
    let mut sb_block = vec![0u8; BLOCK as usize];
    for grp in (1..g.groups).filter(|&x| has_super(x)) {
        put16(&mut sb, 90, grp as u16);
        sb_block[..1024].copy_from_slice(&sb);
        let at = grp * BLOCKS_PER_GROUP * BLOCK;
        dev.write_at(at, &sb_block)?;
        dev.write_at(at + BLOCK, &gdt)?;
    }
    dev.write_at(BLOCK, &gdt)?;
    dev.flush()?;
    put16(&mut sb, 90, 0);
    dev.write_at(1024, &sb)?;
    dev.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mb_blockdev::RamDevice;

    #[test]
    fn sparse_groups() {
        let s: Vec<u64> = (0..60).filter(|&g| has_super(g)).collect();
        assert_eq!(s, [0, 1, 3, 5, 7, 9, 25, 27, 49]);
    }

    #[test]
    fn format_small() {
        let mut d = RamDevice::zeroed(512, 64 * 2048);
        format(
            &mut d,
            &FormatOptions {
                label: "persistence",
                uuid: [7; 16],
                timestamp: 1,
                files: &[("persistence.conf", b"/ union\n")],
            },
        )
        .unwrap();
        let mut sb = [0u8; 1024];
        d.read_at(1024, &mut sb).unwrap();
        assert_eq!(u16::from_le_bytes([sb[56], sb[57]]), 0xEF53);
        assert_eq!(&sb[120..131], b"persistence");
        // 16384 blocks, one group.
        assert_eq!(u32::from_le_bytes(sb[4..8].try_into().unwrap()), 16384);
    }

    #[test]
    fn last_group_dropped_when_tiny() {
        // 32768 + 10 blocks: the 10-block group cannot hold its metadata.
        let g = Geometry::new((BLOCKS_PER_GROUP + 10) * BLOCK).unwrap();
        assert_eq!((g.groups, g.blocks), (1, BLOCKS_PER_GROUP));
    }

    #[test]
    fn rejects_invalid_filenames_without_writing() {
        for bad in [".", "..", "a\0b", "a/b"] {
            let mut dev = RamDevice::zeroed(512, 8 * 2048);
            let opts = FormatOptions {
                label: "test",
                uuid: [1; 16],
                timestamp: 0,
                files: &[(bad, b"x")],
            };
            assert!(format(&mut dev, &opts).is_err());
            assert!(dev.data().iter().all(|&b| b == 0));
        }
        let mut dev = RamDevice::zeroed(512, 8 * 2048);
        let opts = FormatOptions {
            label: "test",
            uuid: [1; 16],
            timestamp: 0,
            files: &[("dup", b"1"), ("dup", b"2")],
        };
        assert!(format(&mut dev, &opts).is_err());
        assert!(dev.data().iter().all(|&b| b == 0));
    }
}
