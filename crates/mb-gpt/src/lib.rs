//! Partition tables: GPT (primary) and MBR ([`mbr`]), behind [`Table`].
//!
//! Reads and writes primary and backup GPTs, creates new tables, and manages
//! *partition windows*: temporary entries that expose a contiguous file
//! (an ISO on the exFAT data partition) as a real partition to the booted OS.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod guid;
pub mod mbr;
mod table;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use mb_blockdev::{BlockDevice, ReadAt};

pub use guid::Guid;
pub use table::{Kind, Part, Table, WindowSpec};

/// Name prefix identifying partition-window entries.
pub const WINDOW_NAME_PREFIX: &str = "mb-window:";

/// Length of an entry's name field, in UTF-16 units.
const NAME_UNITS: usize = 36;

/// GPT attribute bits.
pub mod attr {
    pub const REQUIRED: u64 = 1 << 0;
    pub const NO_BLOCK_IO: u64 = 1 << 1;
    pub const LEGACY_BIOS_BOOTABLE: u64 = 1 << 2;
    /// Microsoft basic data: read-only.
    pub const MS_READ_ONLY: u64 = 1 << 60;
    /// Microsoft basic data: hidden.
    pub const MS_HIDDEN: u64 = 1 << 62;
    /// Microsoft basic data: do not assign a drive letter.
    pub const MS_NO_DRIVE_LETTER: u64 = 1 << 63;
    /// Partition windows are read-only but otherwise visible: an OS looking
    /// for its installation medium (Windows Setup) needs it mounted with a
    /// drive letter, as a real CD would be.
    pub const WINDOW: u64 = MS_READ_ONLY;
}

const SIGNATURE: &[u8; 8] = b"EFI PART";
const HEADER_SIZE: u32 = 92;
pub const DEFAULT_ENTRIES: u32 = 128;
pub const ENTRY_SIZE: u32 = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Io(mb_blockdev::Error),
    NoValidGpt,
    NoFreeEntry,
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
            Error::NoValidGpt => f.write_str("no valid GPT found"),
            Error::NoFreeEntry => f.write_str("no free GPT entry"),
            Error::Invalid(s) => write!(f, "invalid GPT: {s}"),
        }
    }
}

impl core::error::Error for Error {}

pub type Result<T, E = Error> = core::result::Result<T, E>;

/// A partition table entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    pub type_guid: Guid,
    pub unique_guid: Guid,
    pub first_lba: u64,
    pub last_lba: u64,
    pub attributes: u64,
    pub name: String,
}

impl Partition {
    pub fn is_used(&self) -> bool {
        !self.type_guid.is_zero()
    }
    pub fn num_blocks(&self) -> u64 {
        // 0 for an entry that ends before it starts (damaged table).
        self.last_lba
            .checked_sub(self.first_lba)
            .map_or(0, |n| n.saturating_add(1))
    }
    pub fn is_window(&self) -> bool {
        self.is_used() && self.name.starts_with(WINDOW_NAME_PREFIX)
    }

    fn parse(b: &[u8]) -> Self {
        let mut type_guid = [0u8; 16];
        type_guid.copy_from_slice(&b[0..16]);
        let mut unique = [0u8; 16];
        unique.copy_from_slice(&b[16..32]);
        let units: Vec<u16> = b[56..128]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        Partition {
            type_guid: Guid(type_guid),
            unique_guid: Guid(unique),
            first_lba: u64_at(b, 32),
            last_lba: u64_at(b, 40),
            attributes: u64_at(b, 48),
            name: String::from_utf16_lossy(&units),
        }
    }

    fn write(&self, b: &mut [u8]) {
        b.fill(0);
        if !self.is_used() {
            return;
        }
        b[0..16].copy_from_slice(&self.type_guid.0);
        b[16..32].copy_from_slice(&self.unique_guid.0);
        b[32..40].copy_from_slice(&self.first_lba.to_le_bytes());
        b[40..48].copy_from_slice(&self.last_lba.to_le_bytes());
        b[48..56].copy_from_slice(&self.attributes.to_le_bytes());
        for (i, u) in self.name.encode_utf16().take(NAME_UNITS).enumerate() {
            b[56 + 2 * i..58 + 2 * i].copy_from_slice(&u.to_le_bytes());
        }
    }

    pub fn empty() -> Self {
        Partition {
            type_guid: Guid::ZERO,
            unique_guid: Guid::ZERO,
            first_lba: 0,
            last_lba: 0,
            attributes: 0,
            name: String::new(),
        }
    }
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// An in-memory GPT (header fields of the primary copy + entries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gpt {
    pub disk_guid: Guid,
    pub block_size: u32,
    /// Total number of blocks of the disk.
    pub disk_blocks: u64,
    pub first_usable: u64,
    pub last_usable: u64,
    pub entry_size: u32,
    /// All entry slots, used or not (`num_entries` long).
    pub entries: Vec<Partition>,
}

/// What [`Gpt::read`] found on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadStatus {
    pub primary_ok: bool,
    pub backup_ok: bool,
}

impl Gpt {
    /// Creates an empty table for a disk of `disk_blocks` blocks.
    pub fn new(disk_guid: Guid, block_size: u32, disk_blocks: u64) -> Self {
        let entry_blocks = entries_blocks(DEFAULT_ENTRIES, ENTRY_SIZE, block_size);
        Gpt {
            disk_guid,
            block_size,
            disk_blocks,
            first_usable: 2 + entry_blocks,
            last_usable: disk_blocks - 2 - entry_blocks,
            entry_size: ENTRY_SIZE,
            entries: vec![Partition::empty(); DEFAULT_ENTRIES as usize],
        }
    }

    /// Reads the primary GPT, falling back to the backup.
    pub fn read(dev: &mut impl BlockDevice) -> Result<(Self, ReadStatus)> {
        if dev.num_blocks() < 2 {
            return Err(Error::NoValidGpt);
        }
        let primary = read_copy(dev, 1);
        let backup = read_copy(dev, dev.num_blocks() - 1);
        let status = ReadStatus {
            primary_ok: primary.is_ok(),
            backup_ok: backup.is_ok(),
        };
        match (primary, backup) {
            (Ok(g), _) | (Err(_), Ok(g)) => Ok((g, status)),
            (Err(e), Err(_)) => Err(e),
        }
    }

    pub fn partitions(&self) -> impl Iterator<Item = (usize, &Partition)> {
        self.entries.iter().enumerate().filter(|(_, p)| p.is_used())
    }

    fn entries_bytes(&self) -> Vec<u8> {
        let es = self.entry_size as usize;
        let mut buf = vec![0u8; self.entries.len() * es];
        for (i, p) in self.entries.iter().enumerate() {
            p.write(&mut buf[i * es..i * es + 128]);
        }
        let blocks = entries_blocks(self.entries.len() as u32, self.entry_size, self.block_size);
        buf.resize((blocks * u64::from(self.block_size)) as usize, 0);
        buf
    }

    fn header_bytes(
        &self,
        my_lba: u64,
        alt_lba: u64,
        entries_lba: u64,
        entries_crc: u32,
    ) -> Vec<u8> {
        let mut h = vec![0u8; self.block_size as usize];
        h[0..8].copy_from_slice(SIGNATURE);
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&HEADER_SIZE.to_le_bytes());
        h[24..32].copy_from_slice(&my_lba.to_le_bytes());
        h[32..40].copy_from_slice(&alt_lba.to_le_bytes());
        h[40..48].copy_from_slice(&self.first_usable.to_le_bytes());
        h[48..56].copy_from_slice(&self.last_usable.to_le_bytes());
        h[56..72].copy_from_slice(&self.disk_guid.0);
        h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
        h[80..84].copy_from_slice(&(self.entries.len() as u32).to_le_bytes());
        h[84..88].copy_from_slice(&self.entry_size.to_le_bytes());
        h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crc32(&h[..HEADER_SIZE as usize]);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    }

    /// Writes both copies (backup first, so an interrupted write leaves a
    /// valid primary or a valid backup), then a protective MBR if `pmbr`.
    pub fn write(&self, dev: &mut impl BlockDevice, pmbr: bool) -> Result<()> {
        if dev.block_size() != self.block_size || dev.num_blocks() != self.disk_blocks {
            return Err(Error::Invalid("table does not match device geometry"));
        }
        let entries = self.entries_bytes();
        let crc = crc32(&entries[..self.entries.len() * self.entry_size as usize]);
        let entry_blocks = entries.len() as u64 / u64::from(self.block_size);
        let last = self.disk_blocks - 1;
        // The arrays go at LBA 2 and just before the backup header: they
        // must lie outside the usable range, or they would overwrite
        // partition data (a table read from a disk it does not fit, e.g.
        // an image of a larger disk, or one with its array elsewhere).
        let backup_entries = last
            .checked_sub(entry_blocks)
            .ok_or(Error::Invalid("disk too small for the entry array"))?;
        if self.first_usable < 2 + entry_blocks
            || self.last_usable >= backup_entries
            || self.first_usable > self.last_usable
        {
            return Err(Error::Invalid(
                "usable range overlaps the partition entry arrays",
            ));
        }
        let backup_header = self.header_bytes(last, 1, backup_entries, crc);
        let primary_header = self.header_bytes(1, last, 2, crc);
        dev.write_blocks(backup_entries, &entries)?;
        dev.write_blocks(last, &backup_header)?;
        dev.flush()?;
        dev.write_blocks(2, &entries)?;
        dev.write_blocks(1, &primary_header)?;
        if pmbr {
            dev.write_blocks(0, &protective_mbr(self.block_size, self.disk_blocks))?;
        }
        dev.flush()?;
        // Read-back verification of both copies, byte for byte: comparing
        // parsed tables would refuse a good write when `self` holds what
        // the disk does not keep (leftovers in an unused entry, a name
        // longer than its field).
        let mut entries_read = vec![0u8; entries.len()];
        let mut header_read = vec![0u8; self.block_size as usize];
        for (entries_lba, header_lba, header) in [
            (2, 1, &primary_header),
            (backup_entries, last, &backup_header),
        ] {
            dev.read_blocks(entries_lba, &mut entries_read)?;
            dev.read_blocks(header_lba, &mut header_read)?;
            if entries_read != entries || header_read != *header {
                return Err(Error::Invalid("read-back verification failed"));
            }
        }
        Ok(())
    }

    /// Adds a partition in the first free slot; returns the slot index.
    pub fn add(&mut self, p: Partition) -> Result<usize> {
        if p.first_lba > p.last_lba || p.last_lba >= self.disk_blocks {
            return Err(Error::Invalid("partition out of disk bounds"));
        }
        let slot = self
            .entries
            .iter()
            .position(|e| !e.is_used())
            .ok_or(Error::NoFreeEntry)?;
        self.entries[slot] = p;
        Ok(slot)
    }

    /// Adds a partition window covering `[first_lba, last_lba]`.
    pub fn add_window(
        &mut self,
        label: &str,
        unique_guid: Guid,
        first_lba: u64,
        last_lba: u64,
    ) -> Result<usize> {
        self.add_window_as(
            label,
            Guid::BASIC_DATA,
            unique_guid,
            attr::WINDOW,
            first_lba,
            last_lba,
        )
    }

    /// Adds a partition window with this type, unique GUID and attributes
    /// (a partition of a disk image, as the image's table has it). The
    /// name keeps the window prefix, which marks it for removal.
    pub fn add_window_as(
        &mut self,
        label: &str,
        type_guid: Guid,
        unique_guid: Guid,
        attributes: u64,
        first_lba: u64,
        last_lba: u64,
    ) -> Result<usize> {
        let mut name = String::from(WINDOW_NAME_PREFIX);
        // The name field holds 36 UTF-16 units: whole characters only.
        let mut units = WINDOW_NAME_PREFIX.len();
        name.extend(label.chars().take_while(|c| {
            units += c.len_utf16();
            units <= NAME_UNITS
        }));
        self.add(Partition {
            type_guid,
            unique_guid,
            first_lba,
            last_lba,
            attributes,
            name,
        })
    }

    /// Removes all window entries; returns how many were removed.
    pub fn remove_windows(&mut self) -> usize {
        let mut n = 0;
        for e in &mut self.entries {
            if e.is_window() {
                *e = Partition::empty();
                n += 1;
            }
        }
        n
    }

    pub fn windows(&self) -> impl Iterator<Item = &Partition> {
        self.entries.iter().filter(|p| p.is_window())
    }
}

fn entries_blocks(n: u32, size: u32, block_size: u32) -> u64 {
    (u64::from(n) * u64::from(size)).div_ceil(u64::from(block_size))
}

fn crc32(b: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(b);
    h.finalize()
}

fn read_copy(dev: &mut impl BlockDevice, lba: u64) -> Result<Gpt> {
    let bs = dev.block_size();
    let mut h = vec![0u8; bs as usize];
    dev.read_blocks(lba, &mut h)?;
    if &h[0..8] != SIGNATURE {
        return Err(Error::NoValidGpt);
    }
    let hsize = u32_at(&h, 12);
    if !(HEADER_SIZE..=bs).contains(&hsize) {
        return Err(Error::Invalid("header size"));
    }
    let stored_crc = u32_at(&h, 16);
    let mut hc = h[..hsize as usize].to_vec();
    hc[16..20].fill(0);
    if crc32(&hc) != stored_crc {
        return Err(Error::Invalid("header CRC"));
    }
    if u64_at(&h, 24) != lba {
        return Err(Error::Invalid("header MyLBA"));
    }
    let entries_lba = u64_at(&h, 72);
    let num = u32_at(&h, 80);
    let esize = u32_at(&h, 84);
    let array_bytes = u64::from(num) * u64::from(esize);
    if !(128..=4096).contains(&esize)
        || !esize.is_multiple_of(8)
        || num == 0
        || num > 65536
        || array_bytes > 4 << 20
    {
        return Err(Error::Invalid("entry array geometry"));
    }
    let entries_off = entries_lba
        .checked_mul(u64::from(bs))
        .ok_or(Error::Invalid("entry array offset overflow"))?;
    let mut entries_raw = vec![0u8; array_bytes as usize];
    dev.read_at(entries_off, &mut entries_raw)?;
    if crc32(&entries_raw) != u32_at(&h, 88) {
        return Err(Error::Invalid("entries CRC"));
    }
    let entries = entries_raw
        .chunks_exact(esize as usize)
        .map(|c| Partition::parse(&c[..128]))
        .collect();
    let mut disk_guid = [0u8; 16];
    disk_guid.copy_from_slice(&h[56..72]);
    Ok(Gpt {
        disk_guid: Guid(disk_guid),
        block_size: bs,
        disk_blocks: dev.num_blocks(),
        first_usable: u64_at(&h, 40),
        last_usable: u64_at(&h, 48),
        entry_size: esize,
        entries,
    })
}

/// A protective MBR with one 0xEE partition spanning the disk.
pub fn protective_mbr(block_size: u32, disk_blocks: u64) -> Vec<u8> {
    let mut m = vec![0u8; block_size as usize];
    let e = &mut m[446..462];
    e[1] = 0x00;
    e[2] = 0x02; // CHS 0/0/2
    e[4] = 0xEE;
    e[5..8].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    e[8..12].copy_from_slice(&1u32.to_le_bytes());
    let size = u32::try_from(disk_blocks - 1).unwrap_or(u32::MAX);
    e[12..16].copy_from_slice(&size.to_le_bytes());
    m[510] = 0x55;
    m[511] = 0xAA;
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use mb_blockdev::RamDevice;

    fn sample() -> (RamDevice, Gpt) {
        let mut dev = RamDevice::zeroed(512, 65536);
        let mut g = Gpt::new(Guid::from_random([7; 16]), 512, 65536);
        g.add(Partition {
            type_guid: Guid::BASIC_DATA,
            unique_guid: Guid::from_random([1; 16]),
            first_lba: 2048,
            last_lba: 40959,
            attributes: 0,
            name: "MBDATA".into(),
        })
        .unwrap();
        g.write(&mut dev, true).unwrap();
        (dev, g)
    }

    #[test]
    fn roundtrip() {
        let (mut dev, g) = sample();
        let (r, st) = Gpt::read(&mut dev).unwrap();
        assert!(st.primary_ok && st.backup_ok);
        assert_eq!(r, g);
        assert_eq!(r.partitions().next().unwrap().1.name, "MBDATA");
    }

    #[test]
    fn backup_fallback() {
        let (mut dev, g) = sample();
        dev.write_blocks(1, &[0u8; 512]).unwrap();
        let (r, st) = Gpt::read(&mut dev).unwrap();
        assert!(!st.primary_ok && st.backup_ok);
        assert_eq!(r, g);
    }

    #[test]
    fn windows_leave_rest_untouched() {
        let (mut dev, g) = sample();
        let before = dev.data().to_vec();
        let mut w = g.clone();
        w.add_window("ARCH_2026", Guid::from_random([9; 16]), 4096, 8191)
            .unwrap();
        w.write(&mut dev, false).unwrap();
        let (mut r, _) = Gpt::read(&mut dev).unwrap();
        assert_eq!(r.windows().count(), 1);
        assert_eq!(r.remove_windows(), 1);
        r.write(&mut dev, false).unwrap();
        assert_eq!(dev.data(), &before[..]);
    }

    /// Recomputes the CRCs of the copy whose header is at `lba`, after its
    /// entry array (at `entries_lba`) was changed by `edit`.
    fn edit_entries(dev: &mut RamDevice, lba: u64, entries_lba: u64, edit: impl Fn(&mut [u8])) {
        let mut e = vec![0u8; (DEFAULT_ENTRIES * ENTRY_SIZE) as usize];
        dev.read_blocks(entries_lba, &mut e).unwrap();
        edit(&mut e);
        dev.write_blocks(entries_lba, &e).unwrap();
        let mut h = vec![0u8; 512];
        dev.read_blocks(lba, &mut h).unwrap();
        h[88..92].copy_from_slice(&crc32(&e).to_le_bytes());
        h[16..20].fill(0);
        let crc = crc32(&h[..HEADER_SIZE as usize]);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        dev.write_blocks(lba, &h).unwrap();
    }

    #[test]
    fn leftovers_in_an_unused_entry() {
        // Some tools delete a partition by clearing its type only.
        let (mut dev, g) = sample();
        for (lba, entries_lba) in [(1, 2), (65535, 65535 - 32)] {
            edit_entries(&mut dev, lba, entries_lba, |e| {
                e[128 + 32] = 9;
                e[128 + 56] = b'x';
            });
        }
        let (r, st) = Gpt::read(&mut dev).unwrap();
        assert!(st.primary_ok && st.backup_ok);
        assert!(!r.entries[1].is_used());
        assert_ne!(r.entries[1], Partition::empty(), "leftovers read");
        r.write(&mut dev, false).unwrap();
        assert_eq!(Gpt::read(&mut dev).unwrap().0, g);
    }

    /// A disk that keeps the old content of one block, silently.
    struct Stuck(RamDevice, u64);
    impl BlockDevice for Stuck {
        fn block_size(&self) -> u32 {
            self.0.block_size()
        }
        fn num_blocks(&self) -> u64 {
            self.0.num_blocks()
        }
        fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> mb_blockdev::Result<()> {
            self.0.read_blocks(lba, buf)
        }
        fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> mb_blockdev::Result<()> {
            let mut old = vec![0u8; 512];
            self.0.read_blocks(self.1, &mut old)?;
            self.0.write_blocks(lba, buf)?;
            self.0.write_blocks(self.1, &old)
        }
        fn flush(&mut self) -> mb_blockdev::Result<()> {
            self.0.flush()
        }
    }

    #[test]
    fn lost_writes_are_noticed() {
        // Each header and entry array, in turn.
        for lost in [1, 2, 65535 - 32, 65535] {
            let (dev, mut g) = sample();
            g.add_window("W", Guid::from_random([9; 16]), 4096, 8191)
                .unwrap();
            assert_eq!(
                g.write(&mut Stuck(dev, lost), false),
                Err(Error::Invalid("read-back verification failed")),
                "block {lost}"
            );
        }
    }

    #[test]
    fn window_names_fit_their_field() {
        let (mut dev, g) = sample();
        // 26 UTF-16 units are left after the prefix.
        for (label, kept) in [
            ("a".repeat(26), "a".repeat(26)),
            ("a".repeat(27), "a".repeat(26)),
            ("\u{1F4BF}".repeat(20), "\u{1F4BF}".repeat(13)),
            // The last character would be cut in half.
            (
                alloc::format!("a{}", "\u{1F4BF}".repeat(13)),
                alloc::format!("a{}", "\u{1F4BF}".repeat(12)),
            ),
        ] {
            let mut w = g.clone();
            w.add_window(&label, Guid::from_random([9; 16]), 4096, 8191)
                .unwrap();
            w.write(&mut dev, false).unwrap();
            let (r, _) = Gpt::read(&mut dev).unwrap();
            assert_eq!(r, w);
            let name = &r.windows().next().unwrap().name;
            assert_eq!(name.strip_prefix(WINDOW_NAME_PREFIX), Some(&kept[..]));
        }
    }

    #[test]
    fn refuses_tables_overlapping_the_arrays() {
        // A table read from a larger disk: its usable range runs past where
        // the backup array goes on this one.
        let (_, g) = sample();
        let mut small = RamDevice::zeroed(512, 32768);
        let mut h = g.clone();
        h.disk_blocks = 32768;
        assert!(matches!(h.write(&mut small, true), Err(Error::Invalid(_))));
        assert!(small.data().iter().all(|&b| b == 0), "nothing written");
        let mut h = g.clone();
        h.first_usable = 10;
        let (mut dev, _) = sample();
        assert!(h.write(&mut dev, false).is_err());
    }

    #[test]
    fn guid_text() {
        assert_eq!(
            Guid::EFI_SYSTEM.to_string(),
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
        );
        assert_eq!(
            "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"
                .parse::<Guid>()
                .unwrap(),
            Guid::BASIC_DATA
        );
    }
}
