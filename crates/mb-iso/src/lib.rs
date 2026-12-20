//! Probing of ISO 9660 images: volume label, El Torito boot catalog
//! (with real-world quirks handled) and embedded hybrid MBR/GPT.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use mb_blockdev::ReadAt;

pub mod dir;

pub const SECTOR: u64 = 2048;

/// El Torito platform IDs.
pub mod platform {
    pub const X86: u8 = 0x00;
    pub const PPC: u8 = 0x01;
    pub const MAC: u8 = 0x02;
    pub const EFI: u8 = 0xEF;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Io(mb_blockdev::Error),
    NotIso,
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
            Error::NotIso => f.write_str("not an ISO 9660 image"),
            Error::Invalid(s) => write!(f, "invalid image: {s}"),
        }
    }
}

impl core::error::Error for Error {}

pub type Result<T, E = Error> = core::result::Result<T, E>;

/// One El Torito boot entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootEntry {
    pub platform: u8,
    pub bootable: bool,
    /// 0 = no emulation.
    pub media_type: u8,
    /// Real-mode load segment (BIOS entries; 0 means the default 0x07C0).
    pub load_segment: u16,
    /// Sector count field (512-byte units), as stored.
    pub sector_count: u16,
    /// Start of the boot image, in 2048-byte sectors.
    pub load_rba: u32,
    /// Effective byte length of the boot image (quirks resolved).
    pub image_len: u64,
    /// The boot image is a FAT file system (an EFI system partition image).
    pub fat: bool,
}

impl BootEntry {
    /// An EFI boot image: an EFI platform entry, or a no-emulation entry
    /// holding a FAT file system whatever its platform (some ISOs, e.g.
    /// OPNsense's, tag their EFI image x86; firmware such as EDK2 exposes
    /// every El Torito image and boots it all the same).
    pub fn is_efi(&self) -> bool {
        self.platform == platform::EFI || (self.media_type == 0 && self.fat)
    }
    /// A BIOS (x86) no-emulation entry, the kind multiboot's BIOS loader
    /// starts (not a FAT image, which is no BIOS boot code).
    pub fn is_bios_no_emulation(&self) -> bool {
        self.platform == platform::X86 && self.bootable && self.media_type == 0 && !self.fat
    }
    /// A BIOS (x86) floppy emulation entry: its (heads, sectors per track,
    /// 512-byte sectors) for a 1.2, 1.44 or 2.88 MB diskette (media types
    /// 1, 2 and 3), the image starting at `load_rba`.
    pub fn bios_floppy(&self) -> Option<(u32, u32, u32)> {
        if self.platform != platform::X86 || !self.bootable {
            return None;
        }
        match self.media_type {
            1 => Some((2, 15, 2400)),
            2 => Some((2, 18, 2880)),
            3 => Some((2, 36, 5760)),
            _ => None,
        }
    }
    pub fn byte_offset(&self) -> u64 {
        u64::from(self.load_rba) * SECTOR
    }
}

/// Partition table embedded at the start of the image (isohybrid).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hybrid {
    pub mbr: bool,
    pub gpt: bool,
    /// The embedded table declares an EFI System Partition.
    pub has_esp: bool,
}

/// Everything the boot planner needs to know about an ISO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoInfo {
    pub label: String,
    /// Volume space size in bytes (from the PVD).
    pub volume_size: u64,
    pub boot_entries: Vec<BootEntry>,
    pub hybrid: Hybrid,
    /// Joliet / UDF presence (informational).
    pub has_joliet: bool,
    pub has_udf: bool,
}

impl IsoInfo {
    pub fn efi_entries(&self) -> impl Iterator<Item = &BootEntry> {
        self.boot_entries.iter().filter(|e| e.is_efi())
    }
    pub fn uefi_bootable(&self) -> bool {
        self.efi_entries().next().is_some() || self.hybrid.has_esp
    }
}

fn trim(b: &[u8]) -> String {
    let s: String = b
        .iter()
        .map(|&c| {
            if c.is_ascii_graphic() || c == b' ' {
                c as char
            } else {
                ' '
            }
        })
        .collect();
    String::from(s.trim_end())
}

/// Probes an image accessible through byte reads.
pub fn probe(dev: &mut impl ReadAt, image_len: u64) -> Result<IsoInfo> {
    let mut info = IsoInfo {
        label: String::new(),
        volume_size: 0,
        boot_entries: Vec::new(),
        hybrid: Hybrid::default(),
        has_joliet: false,
        has_udf: false,
    };
    let mut have_pvd = false;
    let mut catalog = None;
    let mut sec = vec![0u8; SECTOR as usize];
    for lba in 16..64u64 {
        if (lba + 1) * SECTOR > image_len {
            break;
        }
        dev.read_at(lba * SECTOR, &mut sec)?;
        let id = &sec[1..6];
        match id {
            b"CD001" => match sec[0] {
                0 if &sec[7..30] == b"EL TORITO SPECIFICATION" => {
                    catalog = Some(u32::from_le_bytes(sec[71..75].try_into().unwrap()));
                }
                1 => {
                    have_pvd = true;
                    info.label = trim(&sec[40..72]);
                    let blocks = u32::from_le_bytes(sec[80..84].try_into().unwrap());
                    let bsize = u16::from_le_bytes([sec[128], sec[129]]);
                    info.volume_size = u64::from(blocks) * u64::from(bsize);
                }
                2 if sec[88] == 0x25 && sec[89] == 0x2F => info.has_joliet = true,
                255 => {}
                _ => {}
            },
            b"BEA01" | b"NSR02" | b"NSR03" | b"TEA01" => {
                if id == b"NSR02" || id == b"NSR03" {
                    info.has_udf = true;
                }
            }
            _ => {
                if have_pvd && !info.has_udf {
                    break;
                }
            }
        }
    }
    if !have_pvd {
        return Err(Error::NotIso);
    }
    if let Some(cat) = catalog {
        info.boot_entries = parse_catalog(dev, u64::from(cat) * SECTOR, image_len)?;
    }
    info.hybrid = probe_hybrid(dev, image_len)?;
    Ok(info)
}

fn parse_catalog(dev: &mut impl ReadAt, offset: u64, image_len: u64) -> Result<Vec<BootEntry>> {
    if offset + SECTOR > image_len {
        return Err(Error::Invalid("boot catalog beyond image"));
    }
    let mut cat = vec![0u8; SECTOR as usize];
    dev.read_at(offset, &mut cat)?;
    let v = &cat[0..32];
    if v[0] != 0x01 || v[30] != 0x55 || v[31] != 0xAA {
        return Err(Error::Invalid("boot catalog validation entry"));
    }
    let sum = v.chunks_exact(2).fold(0u16, |s, c| {
        s.wrapping_add(u16::from_le_bytes([c[0], c[1]]))
    });
    if sum != 0 {
        return Err(Error::Invalid("boot catalog checksum"));
    }
    let mut entries = Vec::new();
    let mut add = |e: &[u8], plat: u8, dev: &mut dyn FnMut(&BootEntryRaw) -> (u64, bool)| {
        let raw = BootEntryRaw {
            bootable: e[0] == 0x88,
            media_type: e[1] & 0x0F,
            sector_count: u16::from_le_bytes([e[6], e[7]]),
            load_rba: u32::from_le_bytes(e[8..12].try_into().unwrap()),
        };
        if raw.load_rba == 0 {
            return;
        }
        let (image_len, fat) = dev(&raw);
        entries.push(BootEntry {
            platform: plat,
            bootable: raw.bootable,
            media_type: raw.media_type,
            load_segment: u16::from_le_bytes([e[2], e[3]]),
            sector_count: raw.sector_count,
            load_rba: raw.load_rba,
            image_len,
            fat,
        });
    };
    let mut resolve = |r: &BootEntryRaw| effective_len(dev, r, image_len);
    // Default entry, platform from the validation entry.
    add(&cat[32..64], v[1], &mut resolve);
    // Sections.
    let mut i = 64;
    while i + 32 <= cat.len() {
        let h = &cat[i..i + 32];
        if h[0] != 0x90 && h[0] != 0x91 {
            break;
        }
        let plat = h[1];
        let n = u16::from_le_bytes([h[2], h[3]]) as usize;
        let last = h[0] == 0x91;
        i += 32;
        let mut seen = 0;
        while seen < n && i + 32 <= cat.len() {
            let e = &cat[i..i + 32];
            i += 32;
            if e[0] == 0x44 {
                continue; // extension entry
            }
            add(e, plat, &mut resolve);
            seen += 1;
        }
        if last {
            break;
        }
    }
    Ok(entries)
}

struct BootEntryRaw {
    bootable: bool,
    media_type: u8,
    sector_count: u16,
    load_rba: u32,
}

/// Resolves the real size of a boot image: the 16-bit sector count is often
/// 0, 1 or truncated for EFI images, so prefer the FAT BPB when it is larger.
/// Also tells whether the image is a FAT file system.
fn effective_len(dev: &mut impl ReadAt, r: &BootEntryRaw, image_len: u64) -> (u64, bool) {
    let off = u64::from(r.load_rba) * SECTOR;
    let declared = u64::from(r.sector_count) * 512;
    let mut bpb = [0u8; 512];
    let from_bpb = if off + 512 <= image_len && dev.read_at(off, &mut bpb).is_ok() {
        fat_size(&bpb)
    } else {
        None
    };
    let len = match from_bpb {
        Some(n) if n > declared => n,
        _ if declared > 0 => declared,
        Some(n) => n,
        None => 0,
    };
    (len.min(image_len.saturating_sub(off)), from_bpb.is_some())
}

/// Size in bytes of a FAT file system from its boot sector, if it looks valid.
pub fn fat_size(b: &[u8; 512]) -> Option<u64> {
    if b[510] != 0x55 || b[511] != 0xAA {
        return None;
    }
    let bps = u16::from_le_bytes([b[11], b[12]]);
    if !matches!(bps, 512 | 1024 | 2048 | 4096) || b[13] == 0 || !b[13].is_power_of_two() {
        return None;
    }
    let total16 = u16::from_le_bytes([b[19], b[20]]);
    let total32 = u32::from_le_bytes(b[32..36].try_into().unwrap());
    let total = if total16 != 0 {
        u32::from(total16)
    } else {
        total32
    };
    (total != 0).then(|| u64::from(total) * u64::from(bps))
}

fn probe_hybrid(dev: &mut impl ReadAt, image_len: u64) -> Result<Hybrid> {
    let mut h = Hybrid::default();
    if image_len < 1024 {
        return Ok(h);
    }
    let mut m = [0u8; 1024];
    dev.read_at(0, &mut m)?;
    if m[510] == 0x55 && m[511] == 0xAA {
        for k in 0..4 {
            let e = &m[446 + 16 * k..462 + 16 * k];
            match e[4] {
                0 => {}
                0xEF => {
                    h.mbr = true;
                    h.has_esp = true;
                }
                0xEE => {}
                _ => h.mbr = true,
            }
        }
    }
    if &m[512..520] == b"EFI PART" {
        h.gpt = true;
        let entries_lba = u64::from_le_bytes(m[512 + 72..512 + 80].try_into().unwrap());
        let n = u32::from_le_bytes(m[512 + 80..512 + 84].try_into().unwrap()).min(256);
        let size = u32::from_le_bytes(m[512 + 84..512 + 88].try_into().unwrap());
        if (128..=1024).contains(&size) {
            let len = u64::from(n) * u64::from(size);
            if entries_lba
                .checked_mul(512)
                .and_then(|o| o.checked_add(len))
                .is_some_and(|end| end <= image_len)
            {
                let mut ents = vec![0u8; len as usize];
                dev.read_at(entries_lba * 512, &mut ents)?;
                const ESP: [u8; 16] = [
                    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9,
                    0x3E, 0xC9, 0x3B,
                ];
                if ents.chunks_exact(size as usize).any(|e| e[..16] == ESP) {
                    h.has_esp = true;
                }
            }
        }
    }
    Ok(h)
}

#[cfg(test)]
mod tests;
