//! MBR (DOS) partition tables: four primary entries in sector 0.
//!
//! multiboot drives may use one instead of a GPT (`install --mbr`), for
//! firmware and tools that only understand MBR. Limits: 32-bit sector
//! numbers (2 TiB with 512-byte sectors), four primary entries.
//!
//! Partition windows on MBR drives are a primary entry of type
//! [`TYPE_WINDOW`] recorded in a small marker inside the boot code area
//! ([`MARKER_OFFSET`]), so that only entries multiboot added are removed.
use alloc::vec;

use mb_blockdev::BlockDevice;

use crate::{Error, Result};

/// exFAT / NTFS / IFS.
pub const TYPE_EXFAT: u8 = 0x07;
/// FAT32 with LBA addressing.
pub const TYPE_FAT32_LBA: u8 = 0x0C;
/// FAT32 with CHS addressing.
pub const TYPE_FAT32: u8 = 0x0B;
/// EFI system partition.
pub const TYPE_ESP: u8 = 0xEF;
/// GPT protective entry.
pub const TYPE_PROTECTIVE: u8 = 0xEE;
/// Partition windows (hidden IFS: OSes probe the content, not the type).
pub const TYPE_WINDOW: u8 = 0x17;

/// Boot code bytes `[MARKER_OFFSET, 440)` hold the window marker: boot
/// code written by multiboot stays below it.
pub const MARKER_OFFSET: usize = 424;
const MARKER_MAGIC: &[u8; 7] = b"MBWINDW";

/// One primary entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Entry {
    pub bootable: bool,
    pub ty: u8,
    pub first_lba: u32,
    pub blocks: u32,
}

impl Entry {
    pub fn is_used(&self) -> bool {
        self.ty != 0 && self.blocks != 0
    }

    fn parse(b: &[u8]) -> Self {
        Entry {
            bootable: b[0] == 0x80,
            ty: b[4],
            first_lba: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            blocks: u32::from_le_bytes(b[12..16].try_into().unwrap()),
        }
    }

    fn write(&self, b: &mut [u8]) {
        b.fill(0);
        if !self.is_used() {
            return;
        }
        b[0] = if self.bootable { 0x80 } else { 0 };
        b[1..4].copy_from_slice(&chs(self.first_lba));
        b[4] = self.ty;
        // Saturating: a foreign entry may claim more than 2^32 sectors.
        b[5..8].copy_from_slice(&chs(self.first_lba.saturating_add(self.blocks - 1)));
        b[8..12].copy_from_slice(&self.first_lba.to_le_bytes());
        b[12..16].copy_from_slice(&self.blocks.to_le_bytes());
    }
}

/// CHS address of `lba` (255 heads, 63 sectors), saturated as usual.
fn chs(lba: u32) -> [u8; 3] {
    let (c, h, s) = if lba >= 1024 * 255 * 63 {
        (1023, 254, 63)
    } else {
        (lba / (255 * 63), (lba / 63) % 255, lba % 63 + 1)
    };
    [h as u8, (s as u8) | (((c >> 8) as u8) << 6), c as u8]
}

/// Sector 0 of an MBR disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mbr {
    /// Boot code (and our window marker), bytes 0..440.
    pub code: [u8; 440],
    pub disk_signature: u32,
    pub entries: [Entry; 4],
}

impl Mbr {
    pub fn new(disk_signature: u32) -> Self {
        Mbr {
            code: [0; 440],
            disk_signature,
            entries: [Entry::default(); 4],
        }
    }

    /// Parses sector 0. `None` without the 0x55AA signature.
    pub fn parse(sector: &[u8]) -> Option<Self> {
        if sector.len() < 512 || sector[510] != 0x55 || sector[511] != 0xAA {
            return None;
        }
        let mut code = [0u8; 440];
        code.copy_from_slice(&sector[..440]);
        let mut entries = [Entry::default(); 4];
        for (i, e) in entries.iter_mut().enumerate() {
            *e = Entry::parse(&sector[446 + 16 * i..462 + 16 * i]);
        }
        Some(Mbr {
            code,
            disk_signature: u32::from_le_bytes(sector[440..444].try_into().unwrap()),
            entries,
        })
    }

    pub fn read(dev: &mut impl BlockDevice) -> Result<Self> {
        let mut s = vec![0u8; dev.block_size() as usize];
        dev.read_blocks(0, &mut s)?;
        Mbr::parse(&s).ok_or(Error::Invalid("no MBR signature"))
    }

    /// A GPT's protective MBR (an entry of type 0xEE).
    pub fn is_protective(&self) -> bool {
        self.entries.iter().any(|e| e.ty == TYPE_PROTECTIVE)
    }

    /// Whether this looks like a real MBR partition table: no protective
    /// entry, at least one entry, entries inside the disk and not
    /// overlapping each other (except windows, which overlap by design).
    pub fn is_plausible(&self, disk_blocks: u64) -> bool {
        if self.is_protective() {
            return false;
        }
        let used: alloc::vec::Vec<(usize, &Entry)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.is_used())
            .collect();
        if used.is_empty() {
            return false;
        }
        for (i, e) in &used {
            if e.first_lba == 0 || u64::from(e.first_lba) + u64::from(e.blocks) > disk_blocks {
                return false;
            }
            for (j, f) in &used {
                if i < j
                    && !self.is_window(*i)
                    && !self.is_window(*j)
                    && u64::from(e.first_lba) < u64::from(f.first_lba) + u64::from(f.blocks)
                    && u64::from(f.first_lba) < u64::from(e.first_lba) + u64::from(e.blocks)
                {
                    return false;
                }
            }
        }
        true
    }

    pub fn to_sector(&self, block_size: u32) -> alloc::vec::Vec<u8> {
        let mut s = vec![0u8; block_size as usize];
        s[..440].copy_from_slice(&self.code);
        s[440..444].copy_from_slice(&self.disk_signature.to_le_bytes());
        for (i, e) in self.entries.iter().enumerate() {
            e.write(&mut s[446 + 16 * i..462 + 16 * i]);
        }
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    pub fn write(&self, dev: &mut impl BlockDevice) -> Result<()> {
        let s = self.to_sector(dev.block_size());
        dev.write_blocks(0, &s)?;
        dev.flush()?;
        // Byte for byte: an unused entry is written as zeros, whatever
        // leftovers `self` holds in it.
        let mut read = vec![0u8; s.len()];
        dev.read_blocks(0, &mut read)?;
        if read != s {
            return Err(Error::Invalid("MBR read-back verification failed"));
        }
        Ok(())
    }

    /// Adds a primary entry in the first free slot.
    pub fn add(&mut self, e: Entry) -> Result<usize> {
        let slot = self
            .entries
            .iter()
            .position(|x| !x.is_used())
            .ok_or(Error::NoFreeEntry)?;
        self.entries[slot] = e;
        Ok(slot)
    }

    fn marker_mask(&self) -> u8 {
        let m = &self.code[MARKER_OFFSET..MARKER_OFFSET + 8];
        if &m[..7] == MARKER_MAGIC {
            m[7] & 0x0F
        } else {
            0
        }
    }

    fn set_marker_mask(&mut self, mask: u8) {
        let m = &mut self.code[MARKER_OFFSET..MARKER_OFFSET + 8];
        if mask == 0 {
            m.fill(0);
        } else {
            m[..7].copy_from_slice(MARKER_MAGIC);
            m[7] = mask;
        }
    }

    /// Whether slot `i` is a partition window multiboot added.
    pub fn is_window(&self, i: usize) -> bool {
        self.marker_mask() & (1 << i) != 0
            && self.entries[i].ty == TYPE_WINDOW
            && self.entries[i].is_used()
    }

    /// Adds a window entry covering blocks `first..=last`.
    pub fn add_window(&mut self, first: u64, last: u64) -> Result<usize> {
        if first > last {
            return Err(Error::Invalid("empty or inverted window range"));
        }
        let first32 = u32::try_from(first).map_err(|_| Error::Invalid("beyond MBR range"))?;
        let blocks = last
            .checked_sub(first)
            .and_then(|d| d.checked_add(1))
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(Error::Invalid("too large for MBR"))?;
        first32
            .checked_add(blocks)
            .ok_or(Error::Invalid("beyond MBR range"))?;
        let slot = self.add(Entry {
            bootable: false,
            ty: TYPE_WINDOW,
            first_lba: first32,
            blocks,
        })?;
        let mask = self.marker_mask() | (1 << slot);
        self.set_marker_mask(mask);
        Ok(slot)
    }

    pub fn remove_windows(&mut self) -> usize {
        let mut n = 0;
        for i in 0..4 {
            if self.is_window(i) {
                self.entries[i] = Entry::default();
                n += 1;
            }
        }
        // A marker without its entries (or vice versa) is cleared too.
        if self.marker_mask() != 0 {
            self.set_marker_mask(0);
        }
        n
    }

    pub fn windows(&self) -> impl Iterator<Item = (usize, &Entry)> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(i, _)| self.is_window(*i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mb_blockdev::RamDevice;

    fn sample() -> Mbr {
        let mut m = Mbr::new(0x1234_5678);
        m.add(Entry {
            bootable: false,
            ty: TYPE_EXFAT,
            first_lba: 2048,
            blocks: 40000,
        })
        .unwrap();
        m.add(Entry {
            bootable: true,
            ty: TYPE_ESP,
            first_lba: 43008,
            blocks: 20480,
        })
        .unwrap();
        m
    }

    #[test]
    fn roundtrip_and_windows() {
        let mut dev = RamDevice::zeroed(512, 65536);
        let mut m = sample();
        m.code[0] = 0xEB;
        m.write(&mut dev).unwrap();
        assert!(Mbr::read(&mut dev).unwrap().is_plausible(65536));
        let slot = m.add_window(4096, 5000).unwrap();
        assert_eq!(slot, 2);
        m.write(&mut dev).unwrap();
        let mut r = Mbr::read(&mut dev).unwrap();
        assert!(r.is_plausible(65536), "windows may overlap");
        assert_eq!(r.windows().count(), 1);
        assert_eq!(r.remove_windows(), 1);
        assert_eq!(r.entries[2], Entry::default());
        assert_eq!(r.code[0], 0xEB, "boot code kept");
        assert_eq!(r, {
            let mut s = sample();
            s.code[0] = 0xEB;
            s
        });
    }

    #[test]
    fn foreign_type_0x17_is_not_a_window() {
        let mut m = sample();
        m.add(Entry {
            bootable: false,
            ty: TYPE_WINDOW,
            first_lba: 63488,
            blocks: 1000,
        })
        .unwrap();
        assert_eq!(m.windows().count(), 0);
        assert_eq!(m.remove_windows(), 0);
        assert!(m.entries[2].is_used());
    }

    #[test]
    fn protective_and_garbage_are_not_mbr_tables() {
        let p = crate::protective_mbr(512, 65536);
        assert!(!Mbr::parse(&p).unwrap().is_plausible(65536));
        let mut m = sample();
        m.entries[1].first_lba = 3000; // overlaps the first
        assert!(!m.is_plausible(65536));
        assert!(Mbr::parse(&[0u8; 512]).is_none());
    }

    #[test]
    fn leftovers_in_an_unused_entry() {
        let mut dev = RamDevice::zeroed(512, 65536);
        sample().write(&mut dev).unwrap();
        let mut s = vec![0u8; 512];
        dev.read_blocks(0, &mut s).unwrap();
        s[446 + 2 * 16 + 8] = 5; // a start, without a type or a size
        dev.write_blocks(0, &s).unwrap();
        let m = Mbr::read(&mut dev).unwrap();
        assert_ne!(m, sample());
        m.write(&mut dev).unwrap();
        assert_eq!(Mbr::read(&mut dev).unwrap(), sample());
    }

    #[test]
    fn a_lost_write_is_noticed() {
        struct ReadOnly(RamDevice);
        impl BlockDevice for ReadOnly {
            fn block_size(&self) -> u32 {
                self.0.block_size()
            }
            fn num_blocks(&self) -> u64 {
                self.0.num_blocks()
            }
            fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> mb_blockdev::Result<()> {
                self.0.read_blocks(lba, buf)
            }
            fn write_blocks(&mut self, _: u64, _: &[u8]) -> mb_blockdev::Result<()> {
                Ok(())
            }
            fn flush(&mut self) -> mb_blockdev::Result<()> {
                Ok(())
            }
        }
        let mut dev = ReadOnly(RamDevice::zeroed(512, 65536));
        assert!(sample().write(&mut dev).is_err());
    }

    #[test]
    fn window_limits() {
        let mut m = sample();
        assert!(m.add_window(1 << 32, (1 << 32) + 10).is_err());
        m.add_window(100, 200).unwrap();
        m.add_window(300, 400).unwrap();
        assert_eq!(m.add_window(500, 600), Err(Error::NoFreeEntry));
    }
}
