//! Boot sector and boot region.
use alloc::vec;

use mb_blockdev::{BlockDevice, ReadAt};

use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootSector {
    pub partition_offset: u64,
    pub volume_length: u64,
    pub fat_offset: u32,
    pub fat_length: u32,
    pub cluster_heap_offset: u32,
    pub cluster_count: u32,
    pub root_cluster: u32,
    pub serial: u32,
    pub volume_flags: u16,
    pub sector_shift: u8,
    pub cluster_shift: u8,
    pub percent_in_use: u8,
}

pub const FLAG_VOLUME_DIRTY: u16 = 0x0002;

impl BootSector {
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.len() < 512 || &b[3..11] != b"EXFAT   " || b[510] != 0x55 || b[511] != 0xAA {
            return Err(Error::NotExfat);
        }
        if b[11..64].iter().any(|&x| x != 0) {
            return Err(Error::NotExfat);
        }
        let u32a = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let s = BootSector {
            partition_offset: u64::from_le_bytes(b[64..72].try_into().unwrap()),
            volume_length: u64::from_le_bytes(b[72..80].try_into().unwrap()),
            fat_offset: u32a(80),
            fat_length: u32a(84),
            cluster_heap_offset: u32a(88),
            cluster_count: u32a(92),
            root_cluster: u32a(96),
            serial: u32a(100),
            volume_flags: u16::from_le_bytes([b[106], b[107]]),
            sector_shift: b[108],
            cluster_shift: b[109],
            percent_in_use: b[112],
        };
        if !(9..=12).contains(&s.sector_shift)
            || s.cluster_shift > 25 - s.sector_shift
            || b[110] != 1
            || s.cluster_count == 0
            || s.cluster_count > 0xFFFF_FFF5
            || s.root_cluster < 2
            || s.root_cluster - 2 >= s.cluster_count
            || s.fat_offset < 24
            || s.fat_length == 0
        {
            return Err(Error::Invalid("unsupported boot sector parameters"));
        }
        let fat_end = u64::from(s.fat_offset)
            .checked_add(u64::from(s.fat_length))
            .ok_or(Error::Invalid("unsupported boot sector parameters"))?;
        if fat_end > u64::from(s.cluster_heap_offset) {
            return Err(Error::Invalid("FAT overlaps cluster heap"));
        }
        let fat_entries = (u64::from(s.fat_length) << s.sector_shift) / 4;
        if fat_entries < u64::from(s.cluster_count) + 2 {
            return Err(Error::Invalid("FAT smaller than cluster count"));
        }
        let heap_sectors = u64::from(s.cluster_count)
            .checked_shl(u32::from(s.cluster_shift))
            .and_then(|c| c.checked_add(u64::from(s.cluster_heap_offset)))
            .ok_or(Error::Invalid("volume geometry overflow"))?;
        if heap_sectors > s.volume_length {
            return Err(Error::Invalid("cluster heap exceeds volume length"));
        }
        Ok(s)
    }

    pub fn serialize(&self, sector_size: usize) -> alloc::vec::Vec<u8> {
        let mut b = vec![0u8; sector_size];
        b[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        b[3..11].copy_from_slice(b"EXFAT   ");
        b[64..72].copy_from_slice(&self.partition_offset.to_le_bytes());
        b[72..80].copy_from_slice(&self.volume_length.to_le_bytes());
        b[80..84].copy_from_slice(&self.fat_offset.to_le_bytes());
        b[84..88].copy_from_slice(&self.fat_length.to_le_bytes());
        b[88..92].copy_from_slice(&self.cluster_heap_offset.to_le_bytes());
        b[92..96].copy_from_slice(&self.cluster_count.to_le_bytes());
        b[96..100].copy_from_slice(&self.root_cluster.to_le_bytes());
        b[100..104].copy_from_slice(&self.serial.to_le_bytes());
        b[104..106].copy_from_slice(&0x0100u16.to_le_bytes());
        b[106..108].copy_from_slice(&self.volume_flags.to_le_bytes());
        b[108] = self.sector_shift;
        b[109] = self.cluster_shift;
        b[110] = 1; // NumberOfFats
        b[111] = 0x80; // DriveSelect
        b[112] = self.percent_in_use;
        b[120..510].fill(0xF4); // BootCode: hlt
        b[510] = 0x55;
        b[511] = 0xAA;
        b
    }
}

/// Boot region checksum over sectors 0..=10, skipping VolumeFlags and PercentInUse.
pub fn region_checksum(region: &[u8], sector_size: usize) -> u32 {
    region[..11 * sector_size]
        .iter()
        .enumerate()
        .fold(0u32, |c, (i, &b)| {
            if i == 106 || i == 107 || i == 112 {
                c
            } else {
                c.rotate_right(1).wrapping_add(u32::from(b))
            }
        })
}

/// Writes a full 12-sector boot region at sector `start` (0 = main, 12 = backup).
pub fn write_boot_region(dev: &mut impl BlockDevice, bs: &BootSector, start: u64) -> Result<()> {
    let ss = 1usize << bs.sector_shift;
    let mut region = vec![0u8; 12 * ss];
    region[..ss].copy_from_slice(&bs.serialize(ss));
    for k in 1..=8 {
        let end = (k + 1) * ss;
        region[end - 4..end].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
    }
    let ck = region_checksum(&region, ss);
    for chunk in region[11 * ss..].chunks_exact_mut(4) {
        chunk.copy_from_slice(&ck.to_le_bytes());
    }
    dev.write_at(start * ss as u64, &region)?;
    Ok(())
}

/// Verifies the checksum of the boot region at sector `start`.
pub fn verify_region(dev: &mut impl BlockDevice, sector_size: usize, start: u64) -> Result<bool> {
    let mut region = vec![0u8; 12 * sector_size];
    dev.read_at(start * sector_size as u64, &mut region)?;
    let ck = region_checksum(&region, sector_size);
    Ok(region[11 * sector_size..]
        .chunks_exact(4)
        .all(|c| u32::from_le_bytes(c.try_into().unwrap()) == ck))
}
