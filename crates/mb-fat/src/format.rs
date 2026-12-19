//! Formatter: lays out a fresh FAT32 volume on any block device (at least
//! 32 reserved sectors, with FSInfo at 1 and the backup boot sector at 6,
//! padded to align the data area; two FATs, the root directory in
//! cluster 2).
use alloc::string::String;
use alloc::vec;

use mb_blockdev::{BlockDevice, ReadAt};

use crate::{ATTR_VOLUME_ID, EOC, Error, Result};

const RESERVED: u32 = 32;
const FATS: u32 = 2;
const MIN_CLUSTERS: u64 = 65_525;
const MAX_CLUSTERS: u64 = 0x0FFF_FFF5;

/// Formatting options (the same as `mb_exfat::FormatOptions`).
#[derive(Debug, Clone)]
pub struct FormatOptions {
    /// Cluster size in bytes; `None` picks the conventional default for the size.
    pub cluster_size: Option<u32>,
    /// Volume label (at most 11 ASCII characters; upper-cased).
    pub label: String,
    pub serial: u32,
    /// Offset of the volume on its disk, in sectors (BPB hidden sectors).
    pub partition_offset: u64,
    /// DOS date << 16 | DOS time of the label entry.
    pub timestamp: u32,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            cluster_size: None,
            label: String::new(),
            serial: 0x4D42_0001,
            partition_offset: 0,
            timestamp: 0,
        }
    }
}

/// Cluster size Windows uses for a FAT32 volume of `bytes` (at least the
/// sector size, at most 32 KiB).
pub fn default_cluster_size(bytes: u64) -> u32 {
    const MIB: u64 = 1 << 20;
    match bytes {
        b if b <= 64 * MIB => 512,
        b if b <= 128 * MIB => 1024,
        b if b <= 256 * MIB => 2048,
        b if b <= 8 * 1024 * MIB => 4096,
        b if b <= 16 * 1024 * MIB => 8192,
        b if b <= 32 * 1024 * MIB => 16384,
        _ => 32768,
    }
}

/// Formats `dev` (the whole device is the volume).
pub fn format<D: BlockDevice>(dev: &mut D, opts: &FormatOptions) -> Result<()> {
    let bps = dev.block_size();
    let total = dev.num_blocks();
    if !bps.is_power_of_two() || !(512..=4096).contains(&bps) {
        return Err(Error::Invalid("unsupported sector size"));
    }
    if total > u64::from(u32::MAX) {
        return Err(Error::Invalid("volume too large for FAT32 (2^32 sectors)"));
    }
    let cs = opts
        .cluster_size
        .unwrap_or_else(|| default_cluster_size(dev.size()))
        .max(bps);
    if !cs.is_power_of_two() || cs / bps > 128 {
        return Err(Error::Invalid("unsupported cluster size"));
    }
    let spc = u64::from(cs / bps);
    // FAT size: the smallest that covers the clusters left beside it
    // (with the fewest reserved sectors, so the most clusters).
    let mut fat = 1u64;
    loop {
        let data = total
            .checked_sub(u64::from(RESERVED) + u64::from(FATS) * fat)
            .ok_or(Error::TooSmall)?;
        let clusters = data / spc;
        let need = ((clusters + 2) * 4).div_ceil(u64::from(bps));
        if need <= fat {
            break;
        }
        fat = need;
    }
    // Reserved sectors padded so that the data area (and every cluster)
    // starts on a 1 MiB boundary of the volume (64 KiB below 64 MiB), as
    // the exFAT formatter does: whole flash pages per cluster, and file
    // offsets the boot menus can use for windows (persistence files must
    // be 4 KiB aligned). Fewer data sectors: the FAT above still covers
    // the clusters.
    let align_bytes: u64 = if dev.size() >= 64 << 20 {
        1 << 20
    } else {
        64 << 10
    };
    let align = (align_bytes / u64::from(bps)).max(spc);
    let reserved = (u64::from(RESERVED) + u64::from(FATS) * fat).div_ceil(align) * align
        - u64::from(FATS) * fat;
    let reserved = u16::try_from(reserved).map_err(|_| Error::Invalid("FAT too large"))?;
    let clusters = total
        .checked_sub(u64::from(reserved) + u64::from(FATS) * fat)
        .ok_or(Error::TooSmall)?
        / spc;
    if clusters < MIN_CLUSTERS {
        return Err(Error::TooSmall);
    }
    if clusters > MAX_CLUSTERS {
        return Err(Error::Invalid("too many clusters: use larger clusters"));
    }
    let label = {
        let mut l = [b' '; 11];
        let up = opts.label.to_ascii_uppercase();
        if up.len() > 11 || !up.bytes().all(|c| c.is_ascii_graphic() || c == b' ') {
            return Err(Error::InvalidName);
        }
        if up.is_empty() {
            l.copy_from_slice(b"NO NAME    ");
        } else {
            l[..up.len()].copy_from_slice(up.as_bytes());
        }
        l
    };

    // Boot sector.
    let b = bps as usize;
    let mut bs = vec![0u8; b];
    bs[..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    bs[3..11].copy_from_slice(b"MSWIN4.1");
    bs[11..13].copy_from_slice(&(bps as u16).to_le_bytes());
    bs[13] = spc as u8;
    bs[14..16].copy_from_slice(&reserved.to_le_bytes());
    bs[16] = FATS as u8;
    bs[21] = 0xF8;
    bs[24..26].copy_from_slice(&63u16.to_le_bytes());
    bs[26..28].copy_from_slice(&255u16.to_le_bytes());
    bs[28..32]
        .copy_from_slice(&(opts.partition_offset.min(u64::from(u32::MAX)) as u32).to_le_bytes());
    bs[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    bs[36..40].copy_from_slice(&(fat as u32).to_le_bytes());
    bs[44..48].copy_from_slice(&2u32.to_le_bytes());
    bs[48..50].copy_from_slice(&1u16.to_le_bytes());
    bs[50..52].copy_from_slice(&6u16.to_le_bytes());
    bs[64] = 0x80;
    bs[66] = 0x29;
    bs[67..71].copy_from_slice(&opts.serial.to_le_bytes());
    bs[71..82].copy_from_slice(&label);
    bs[82..90].copy_from_slice(b"FAT32   ");
    // Not bootable: `int 18h` (boot failure) if started anyway.
    bs[90..92].copy_from_slice(&[0xCD, 0x18]);
    bs[510] = 0x55;
    bs[511] = 0xAA;
    if b > 512 {
        bs[b - 2] = 0x55;
        bs[b - 1] = 0xAA;
    }
    // FSInfo.
    let mut fi = vec![0u8; b];
    fi[..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    fi[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    fi[488..492].copy_from_slice(&((clusters - 1) as u32).to_le_bytes());
    fi[492..496].copy_from_slice(&3u32.to_le_bytes());
    fi[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
    // Third sector of the boot record carries a signature too.
    let mut third = vec![0u8; b];
    third[510] = 0x55;
    third[511] = 0xAA;

    // Zero the reserved area, the FATs and the root cluster.
    let zero_end = u64::from(reserved) + u64::from(FATS) * fat + spc;
    let chunk = 256u64;
    let zeros = vec![0u8; (chunk * u64::from(bps)) as usize];
    let mut lba = 0;
    while lba < zero_end {
        let n = chunk.min(zero_end - lba);
        dev.write_blocks(lba, &zeros[..(n * u64::from(bps)) as usize])?;
        lba += n;
    }
    for base in [0u64, 6] {
        dev.write_blocks(base, &bs)?;
        dev.write_blocks(base + 1, &fi)?;
        dev.write_blocks(base + 2, &third)?;
    }
    let mut head = [0u8; 12];
    head[..4].copy_from_slice(&0x0FFF_FFF8u32.to_le_bytes());
    head[4..8].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
    head[8..12].copy_from_slice(&EOC.to_le_bytes());
    for copy in 0..u64::from(FATS) {
        dev.write_at((u64::from(reserved) + copy * fat) * u64::from(bps), &head)?;
    }
    if !opts.label.is_empty() {
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(&label);
        e[11] = ATTR_VOLUME_ID;
        let (date, time) = crate::dos_date_time(opts.timestamp);
        e[22..24].copy_from_slice(&time.to_le_bytes());
        e[24..26].copy_from_slice(&date.to_le_bytes());
        let root = (u64::from(reserved) + u64::from(FATS) * fat) * u64::from(bps);
        dev.write_at(root, &e)?;
    }
    dev.flush()?;
    Ok(())
}
