//! What an image file holds, found from its bytes (the extension only
//! selects candidates): an ISO 9660 image, a raw disk image (`.img`: a
//! partition table, or a whole-disk file system) or a UEFI application
//! (`.efi`).
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use mb_blockdev::{BlockDevice, ReadAt};
use mb_gpt::{Guid, Table, mbr};
use mb_iso::IsoInfo;

#[derive(Debug, Clone)]
pub enum Content {
    Iso(IsoInfo),
    Disk(DiskInfo),
    Efi(EfiInfo),
}

impl Content {
    /// One line for menus and listings.
    pub fn label(&self) -> String {
        match self {
            Content::Iso(i) => i.label.clone(),
            Content::Disk(d) => d.describe(),
            Content::Efi(e) => format!("EFI application ({})", machine_name(e.machine)),
        }
    }
}

/// Partitioning of a disk image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Gpt,
    Mbr,
    /// No partition table: a file system on the whole image (a
    /// "superfloppy"), see [`DiskInfo::whole_fs`].
    None,
}

/// A partition inside a disk image, in 512-byte sectors of the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskPart {
    pub first_lba: u64,
    pub blocks: u64,
    /// GPT: type, unique GUID, attributes.
    pub gpt: Option<(Guid, Guid, u64)>,
    /// MBR type byte (0 on GPT).
    pub mbr_type: u8,
    /// GPT name (empty on MBR).
    pub name: String,
    /// EFI system partition (GPT type, or MBR type 0xEF).
    pub esp: bool,
    /// A partition type the firmware's FAT driver may mount (ESP, GPT basic
    /// data, MBR FAT types): where `\EFI\BOOT\BOOT<ARCH>.EFI` can be.
    pub fat_like: bool,
}

impl DiskPart {
    /// GPT type for a window on a GPT drive (MBR types mapped).
    pub fn gpt_type(&self) -> Guid {
        match self.gpt {
            Some((t, ..)) => t,
            None if self.esp => Guid::EFI_SYSTEM,
            None if self.mbr_type == 0x83 => Guid::LINUX_FS,
            None => Guid::BASIC_DATA,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskInfo {
    pub scheme: Scheme,
    pub parts: Vec<DiskPart>,
    /// File system found on the whole image (no partition table).
    pub whole_fs: Option<&'static str>,
    /// Sector 0 carries boot code and the 0x55AA signature: bootable by a
    /// BIOS as a hard disk.
    pub bios_bootable: bool,
}

impl DiskInfo {
    pub fn describe(&self) -> String {
        match self.scheme {
            Scheme::None => format!(
                "disk image ({})",
                self.whole_fs.unwrap_or("no partition table")
            ),
            s => format!(
                "disk image ({}, {} partition{})",
                if s == Scheme::Gpt { "GPT" } else { "MBR" },
                self.parts.len(),
                if self.parts.len() == 1 { "" } else { "s" }
            ),
        }
    }

    /// Whether UEFI firmware can find a boot loader on it: an ESP or a FAT
    /// partition, or a FAT file system on the whole image.
    pub fn uefi_bootable(&self) -> bool {
        self.parts.iter().any(|p| p.fat_like) || self.whole_fs.is_some_and(|f| f.starts_with("FAT"))
    }
}

/// A PE/COFF image (UEFI application, driver).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EfiInfo {
    /// COFF machine: 0x8664 x64, 0xAA64 AArch64, 0x014C IA-32,
    /// 0x01C2 ARM.
    pub machine: u16,
    /// 10: EFI application, 11: boot service driver, 12: runtime driver.
    pub subsystem: u16,
}

pub const MACHINE_X64: u16 = 0x8664;
pub const MACHINE_AA64: u16 = 0xaa64;
pub const MACHINE_IA32: u16 = 0x014c;
/// 32-bit ARM (`IMAGE_FILE_MACHINE_ARMTHUMB_MIXED` in the UEFI spec).
pub const MACHINE_ARM: u16 = 0x01c2;
pub const SUBSYSTEM_EFI_APPLICATION: u16 = 10;

pub fn machine_name(m: u16) -> &'static str {
    match m {
        MACHINE_X64 => "x64",
        MACHINE_AA64 => "AArch64",
        MACHINE_IA32 => "IA-32",
        MACHINE_ARM => "ARM",
        0x5064 => "RISC-V 64",
        _ => "unknown machine",
    }
}

/// Parses a PE header.
pub fn probe_efi(dev: &mut impl ReadAt, len: u64) -> Result<EfiInfo, String> {
    let mut h = [0u8; 512];
    if len < 512 {
        return Err("too small for a PE image".into());
    }
    dev.read_at(0, &mut h).map_err(|e| e.to_string())?;
    if &h[..2] != b"MZ" {
        return Err("not a PE image (no MZ header)".into());
    }
    let pe = u32::from_le_bytes([h[0x3c], h[0x3d], h[0x3e], h[0x3f]]) as u64;
    let mut p = [0u8; 24 + 72];
    if pe + p.len() as u64 > len {
        return Err("truncated PE header".into());
    }
    dev.read_at(pe, &mut p).map_err(|e| e.to_string())?;
    if &p[..4] != b"PE\0\0" {
        return Err("not a PE image (no PE signature)".into());
    }
    let machine = u16::from_le_bytes([p[4], p[5]]);
    // The optional header follows the 20-byte COFF header; its Subsystem
    // field is at offset 68 in both PE32 and PE32+.
    let magic = u16::from_le_bytes([p[24], p[25]]);
    if magic != 0x10b && magic != 0x20b {
        return Err("PE image without an optional header".into());
    }
    let subsystem = u16::from_le_bytes([p[24 + 68], p[24 + 69]]);
    Ok(EfiInfo { machine, subsystem })
}

/// File system on a volume's first sector, by its boot sector.
fn boot_sector_fs(s: &[u8]) -> Option<&'static str> {
    if s.len() < 512 || s[510] != 0x55 || s[511] != 0xaa {
        return None;
    }
    if &s[3..11] == b"EXFAT   " {
        Some("exFAT")
    } else if &s[3..11] == b"NTFS    " {
        Some("NTFS")
    } else if &s[82..87] == b"FAT32" {
        Some("FAT32")
    } else if &s[54..57] == b"FAT" {
        Some("FAT")
    } else {
        None
    }
}

fn mbr_fat_like(ty: u8) -> bool {
    matches!(ty, 0x01 | 0x04 | 0x06 | 0x0b | 0x0c | 0x0e | mbr::TYPE_ESP)
}

/// Reads a disk image's partitioning. `dev` presents the image with
/// 512-byte blocks.
pub fn probe_disk<D: BlockDevice>(dev: &mut D) -> Result<DiskInfo, String> {
    if dev.block_size() != 512 {
        return Err("disk images are read with 512-byte sectors".into());
    }
    if dev.num_blocks() < 2 {
        return Err("too small for a disk image".into());
    }
    let mut s0 = vec![0u8; 512];
    dev.read_blocks(0, &mut s0).map_err(|e| e.to_string())?;
    let signed = s0[510] == 0x55 && s0[511] == 0xaa;
    let code = s0[..440].iter().any(|&b| b != 0);
    let whole_fs = boot_sector_fs(&s0);
    let table = Table::read(dev).ok();
    let (scheme, parts) = match table {
        Some(Table::Gpt(g, _)) => (
            Scheme::Gpt,
            g.partitions()
                .map(|(_, p)| {
                    let esp = p.type_guid == Guid::EFI_SYSTEM;
                    DiskPart {
                        first_lba: p.first_lba,
                        blocks: p.num_blocks(),
                        gpt: Some((p.type_guid, p.unique_guid, p.attributes)),
                        mbr_type: 0,
                        name: p.name.clone(),
                        esp,
                        fat_like: esp || p.type_guid == Guid::BASIC_DATA,
                    }
                })
                .collect(),
        ),
        // A FAT/NTFS boot sector also parses as a (bogus) MBR: the file
        // system wins.
        Some(Table::Mbr(m)) if whole_fs.is_none() => (
            Scheme::Mbr,
            m.entries
                .iter()
                .filter(|e| {
                    e.is_used()
                        && e.ty != mbr::TYPE_PROTECTIVE
                        && !matches!(e.ty, 0x05 | 0x0f | 0x85)
                })
                .map(|e| DiskPart {
                    first_lba: u64::from(e.first_lba),
                    blocks: u64::from(e.blocks),
                    gpt: None,
                    mbr_type: e.ty,
                    name: String::new(),
                    esp: e.ty == mbr::TYPE_ESP,
                    fat_like: mbr_fat_like(e.ty),
                })
                .collect(),
        ),
        _ => (Scheme::None, Vec::new()),
    };
    if scheme == Scheme::None && whole_fs.is_none() {
        return Err("no partition table or file system found".into());
    }
    Ok(DiskInfo {
        scheme,
        parts,
        whole_fs: if scheme == Scheme::None {
            whole_fs
        } else {
            None
        },
        // A GPT's protective MBR may carry BIOS code too (hybrid images).
        bios_bootable: signed && code && (scheme != Scheme::None || whole_fs.is_some()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mb_blockdev::RamDevice;

    fn pe(machine: u16, subsystem: u16, plus: bool) -> Vec<u8> {
        let mut b = vec![0u8; 1024];
        b[..2].copy_from_slice(b"MZ");
        b[0x3c] = 0x80;
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        b[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        let magic: u16 = if plus { 0x20b } else { 0x10b };
        b[0x98..0x9a].copy_from_slice(&magic.to_le_bytes());
        b[0x98 + 68..0x98 + 70].copy_from_slice(&subsystem.to_le_bytes());
        b
    }

    #[test]
    fn pe_headers() {
        for plus in [false, true] {
            let mut d = RamDevice::new(pe(MACHINE_X64, 10, plus), 512);
            assert_eq!(
                probe_efi(&mut d, 1024),
                Ok(EfiInfo {
                    machine: MACHINE_X64,
                    subsystem: 10
                })
            );
        }
        let mut bad = pe(MACHINE_X64, 10, true);
        bad[0x80] = b'X';
        assert!(probe_efi(&mut RamDevice::new(bad, 512), 1024).is_err());
        assert!(probe_efi(&mut RamDevice::new(vec![0; 1024], 512), 1024).is_err());
    }

    #[test]
    fn gpt_image() {
        let mut d = RamDevice::zeroed(512, 8192);
        let mut g = mb_gpt::Gpt::new(Guid([7; 16]), 512, 8192);
        g.add(mb_gpt::Partition {
            type_guid: Guid::EFI_SYSTEM,
            unique_guid: Guid([1; 16]),
            first_lba: 2048,
            last_lba: 4095,
            attributes: 0,
            name: "EFI".into(),
        })
        .unwrap();
        g.add(mb_gpt::Partition {
            type_guid: Guid::LINUX_FS,
            unique_guid: Guid([2; 16]),
            first_lba: 4096,
            last_lba: 8000,
            attributes: 0,
            name: "root".into(),
        })
        .unwrap();
        g.write(&mut d, true).unwrap();
        let i = probe_disk(&mut d).unwrap();
        assert_eq!(i.scheme, Scheme::Gpt);
        assert_eq!(i.parts.len(), 2);
        assert!(i.parts[0].esp && !i.parts[1].fat_like);
        assert_eq!(i.parts[1].gpt_type(), Guid::LINUX_FS);
        assert!(i.uefi_bootable());
        assert!(!i.bios_bootable);
        assert_eq!(i.describe(), "disk image (GPT, 2 partitions)");
        // BIOS code in the protective MBR (hybrid image).
        let mut s = vec![0u8; 512];
        d.read_blocks(0, &mut s).unwrap();
        s[0] = 0xeb;
        d.write_blocks(0, &s).unwrap();
        assert!(probe_disk(&mut d).unwrap().bios_bootable);
    }

    #[test]
    fn mbr_image_and_superfloppy() {
        let mut d = RamDevice::zeroed(512, 8192);
        let mut m = mbr::Mbr::new(0x1234);
        m.code[0] = 0xfa;
        m.add(mbr::Entry {
            bootable: true,
            ty: 0x0c,
            first_lba: 2048,
            blocks: 4096,
        })
        .unwrap();
        m.add(mbr::Entry {
            bootable: false,
            ty: 0x83,
            first_lba: 6144,
            blocks: 2048,
        })
        .unwrap();
        m.write(&mut d).unwrap();
        let i = probe_disk(&mut d).unwrap();
        assert_eq!(i.scheme, Scheme::Mbr);
        assert!(i.parts[0].fat_like && i.bios_bootable && i.uefi_bootable());
        assert_eq!(i.parts[1].gpt_type(), Guid::LINUX_FS);

        // A FAT file system on the whole image.
        let mut f = RamDevice::zeroed(512, 128 * 2048);
        mb_fat::format(&mut f, &mb_fat::FormatOptions::default()).unwrap();
        let i = probe_disk(&mut f).unwrap();
        assert_eq!((i.scheme, i.whole_fs), (Scheme::None, Some("FAT32")));
        assert!(i.uefi_bootable());

        assert!(probe_disk(&mut RamDevice::zeroed(512, 64)).is_err());
    }
}
