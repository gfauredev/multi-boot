//! Formatter: lays out a fresh exFAT volume on any block device.
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use mb_blockdev::{BlockDevice, ReadAt};

use crate::boot::{BootSector, write_boot_region};
use crate::entry::{ENTRY, T_BITMAP, T_LABEL, T_UPCASE};
use crate::{Error, Result, upcase};

/// Formatting options.
#[derive(Debug, Clone)]
pub struct FormatOptions {
    /// Cluster size in bytes; `None` picks the conventional default for the size.
    pub cluster_size: Option<u32>,
    /// Volume label (at most 11 UTF-16 units).
    pub label: String,
    pub serial: u32,
    /// Offset of the volume on its disk, in sectors (informational).
    pub partition_offset: u64,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            cluster_size: None,
            label: String::new(),
            serial: 0x4D42_0001,
            partition_offset: 0,
        }
    }
}

/// Cluster size conventionally used for a volume of `bytes`.
pub fn default_cluster_size(bytes: u64) -> u32 {
    const MIB: u64 = 1 << 20;
    if bytes <= 256 * MIB {
        4096
    } else if bytes <= 32 * 1024 * MIB {
        32 * 1024
    } else {
        128 * 1024
    }
}

/// Computed volume geometry (all values in sectors except where noted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub sector_shift: u8,
    pub cluster_shift: u8,
    pub volume_length: u64,
    pub fat_offset: u32,
    pub fat_length: u32,
    pub heap_offset: u32,
    pub cluster_count: u32,
}

pub fn layout(sector_size: u32, volume_sectors: u64, cluster_size: u32) -> Result<Layout> {
    if !sector_size.is_power_of_two() || !(512..=4096).contains(&sector_size) {
        return Err(Error::Invalid("sector size must be 512..4096"));
    }
    if !cluster_size.is_power_of_two() || cluster_size < sector_size || cluster_size > 32 << 20 {
        return Err(Error::Invalid(
            "cluster size must be a power of two between the sector size and 32 MiB",
        ));
    }
    let ss = sector_size.trailing_zeros() as u8;
    let spc = u64::from(cluster_size / sector_size);
    let bytes = volume_sectors << ss;
    let align_bytes: u64 = if bytes >= 64 << 20 { 1 << 20 } else { 64 << 10 };
    let align = (align_bytes >> ss).max(spc);
    let fat_offset = 24u64.div_ceil(align) * align;
    if volume_sectors <= fat_offset + align {
        return Err(Error::Invalid("volume too small"));
    }
    let max_clusters = (volume_sectors - fat_offset) / spc;
    let fat_length = ((max_clusters + 2) * 4).div_ceil(u64::from(sector_size));
    let heap_offset = (fat_offset + fat_length).div_ceil(align) * align;
    if heap_offset >= volume_sectors {
        return Err(Error::Invalid("volume too small"));
    }
    let cluster_count = (volume_sectors - heap_offset) / spc;
    if cluster_count < 8 {
        return Err(Error::Invalid("volume too small"));
    }
    if cluster_count > 0xFFFF_FFF5 || heap_offset > u64::from(u32::MAX) {
        return Err(Error::Invalid("volume too large for this cluster size"));
    }
    Ok(Layout {
        sector_shift: ss,
        cluster_shift: (spc.trailing_zeros()) as u8,
        volume_length: volume_sectors,
        fat_offset: fat_offset as u32,
        fat_length: fat_length as u32,
        heap_offset: heap_offset as u32,
        cluster_count: cluster_count as u32,
    })
}

/// Formats `dev` as exFAT.
pub fn format(dev: &mut impl BlockDevice, opts: &FormatOptions) -> Result<()> {
    let ssz = dev.block_size();
    let bytes = dev.size();
    let csz = opts
        .cluster_size
        .unwrap_or_else(|| default_cluster_size(bytes));
    let l = layout(ssz, dev.num_blocks(), csz)?;
    let label: Vec<u16> = opts.label.encode_utf16().collect();
    if label.len() > 11 {
        return Err(Error::Invalid("label longer than 11 characters"));
    }
    let cs = u64::from(csz);
    let cluster_off = |c: u32| (u64::from(l.heap_offset) << l.sector_shift) + u64::from(c - 2) * cs;

    // Metadata clusters: bitmap, up-case table, root directory.
    let bitmap_len = u64::from(l.cluster_count).div_ceil(8);
    let bitmap_clusters = bitmap_len.div_ceil(cs) as u32;
    let up = upcase::compress(&upcase::generate());
    let up_clusters = (up.len() as u64).div_ceil(cs) as u32;
    let bitmap_first = 2u32;
    let up_first = bitmap_first + bitmap_clusters;
    let root_first = up_first + up_clusters;
    let used = bitmap_clusters + up_clusters + 1;
    if used >= l.cluster_count {
        return Err(Error::Invalid("volume too small"));
    }

    // Zero boot regions and the FAT.
    zero(dev, 0, 24 << l.sector_shift)?;
    zero(
        dev,
        u64::from(l.fat_offset) << l.sector_shift,
        u64::from(l.fat_length) << l.sector_shift,
    )?;

    // FAT: media + reserved, then one chain per metadata object.
    let mut fat = Vec::with_capacity((used as usize + 2) * 4);
    fat.extend_from_slice(&0xFFFF_FFF8u32.to_le_bytes());
    fat.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    for (first, n) in [
        (bitmap_first, bitmap_clusters),
        (up_first, up_clusters),
        (root_first, 1),
    ] {
        for k in 0..n {
            let next = if k + 1 == n {
                0xFFFF_FFFF
            } else {
                first + k + 1
            };
            fat.extend_from_slice(&next.to_le_bytes());
        }
    }
    dev.write_at(u64::from(l.fat_offset) << l.sector_shift, &fat)?;

    // Allocation bitmap.
    let mut bitmap = vec![0u8; (u64::from(bitmap_clusters) * cs) as usize];
    for c in 0..used as usize {
        bitmap[c / 8] |= 1 << (c % 8);
    }
    dev.write_at(cluster_off(bitmap_first), &bitmap)?;

    // Up-case table.
    let mut upbuf = up.clone();
    upbuf.resize((u64::from(up_clusters) * cs) as usize, 0);
    dev.write_at(cluster_off(up_first), &upbuf)?;

    // Root directory.
    let mut root = vec![0u8; cs as usize];
    let mut i = 0;
    if !label.is_empty() {
        let e = &mut root[i * ENTRY..(i + 1) * ENTRY];
        e[0] = T_LABEL;
        e[1] = label.len() as u8;
        for (j, u) in label.iter().enumerate() {
            e[2 + 2 * j..4 + 2 * j].copy_from_slice(&u.to_le_bytes());
        }
        i += 1;
    }
    {
        let e = &mut root[i * ENTRY..(i + 1) * ENTRY];
        e[0] = T_BITMAP;
        e[20..24].copy_from_slice(&bitmap_first.to_le_bytes());
        e[24..32].copy_from_slice(&bitmap_len.to_le_bytes());
        i += 1;
    }
    {
        let e = &mut root[i * ENTRY..(i + 1) * ENTRY];
        e[0] = T_UPCASE;
        e[4..8].copy_from_slice(&upcase::checksum(&up).to_le_bytes());
        e[20..24].copy_from_slice(&up_first.to_le_bytes());
        e[24..32].copy_from_slice(&(up.len() as u64).to_le_bytes());
    }
    dev.write_at(cluster_off(root_first), &root)?;

    // Boot regions last: the volume only becomes recognisable once complete.
    let bs = BootSector {
        partition_offset: opts.partition_offset,
        volume_length: l.volume_length,
        fat_offset: l.fat_offset,
        fat_length: l.fat_length,
        cluster_heap_offset: l.heap_offset,
        cluster_count: l.cluster_count,
        root_cluster: root_first,
        serial: opts.serial,
        volume_flags: 0,
        sector_shift: l.sector_shift,
        cluster_shift: l.cluster_shift,
        percent_in_use: 0xFF,
    };
    write_boot_region(dev, &bs, 0)?;
    write_boot_region(dev, &bs, 12)?;
    dev.flush()?;
    Ok(())
}

fn zero(dev: &mut impl BlockDevice, offset: u64, len: u64) -> Result<()> {
    let chunk = vec![0u8; 1 << 20];
    let mut pos = 0;
    while pos < len {
        let n = core::cmp::min(len - pos, chunk.len() as u64) as usize;
        dev.write_at(offset + pos, &chunk[..n])?;
        pos += n as u64;
    }
    Ok(())
}
