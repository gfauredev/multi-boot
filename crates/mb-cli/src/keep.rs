//! Non-destructive install (`install --non-destructive`): turns a disk into
//! a multiboot drive without touching the files of its partitions, and
//! changing as little of them as it can.
//!
//! Free (unpartitioned) space comes first. The ESP goes there, and so does
//! a new data partition when what is left is worth one ([`MIN_NEW_DATA`]),
//! preferably before the ESP: tools that open only a removable drive's
//! first partition (Windows before 10 1703) then find the images. Otherwise
//! the disk's first exFAT or FAT32 partition becomes the data partition;
//! when no free space fits the ESP, the ESP goes into the free tail of that
//! partition, whose file system (and partition) is shrunk first: only its
//! size fields change, and only when no allocated cluster lies in the part
//! given up. The partition table keeps every entry and its identifiers
//! (entries are added, one may end earlier). The legacy BIOS boot code is
//! installed when the gap before the first partition is free (all zero).
use anyhow::{Context, Result, bail};
use mb_blockdev::{BlockDevice, ReadAt, Slice};
use mb_fs::DataFs;
use mb_gpt::mbr;
use mb_gpt::{Guid, Partition, Table};

use crate::drive::{DATA_NAME, ESP_NAME, Entropy};

const MIB: u64 = 1 << 20;
/// Smallest new data partition made next to an existing exFAT or FAT32
/// one, which serves otherwise: smaller, it would hold few images.
const MIN_NEW_DATA: u64 = 1 << 30;
/// Smallest new data partition on a disk without one (as `install`).
const MIN_DATA: u64 = 32 * MIB;

/// What a non-destructive install changes, in blocks.
#[derive(Debug)]
pub struct Plan {
    pub gpt: bool,
    pub fs: mb_fs::Kind,
    /// Index of the kept data partition in the table; `None`: a new one,
    /// made in free space.
    pub data_index: Option<usize>,
    pub data_first: u64,
    pub data_last: u64,
    /// New last block of the data partition, when it is shrunk.
    pub shrink_to: Option<u64>,
    pub esp_first: u64,
    pub esp_last: u64,
    pub esp_fs: crate::esp::EspFs,
    /// First block of the first partition, once the plan is applied.
    pub first_part: u64,
    /// Whether the gap before the first partition can take the BIOS loader
    /// (`None`), or why not.
    pub bios_blocker: Option<String>,
}

impl Plan {
    pub fn compute(
        dev: &mut impl BlockDevice,
        esp_size: u64,
        esp_fs: crate::esp::EspFs,
        stage2_sectors: Option<u64>,
    ) -> Result<Self> {
        let bs = u64::from(dev.block_size());
        if bs == 0 || bs > MIB || !MIB.is_multiple_of(bs) {
            bail!("unsupported sector size {bs}");
        }
        let align = MIB / bs;
        let table = Table::read(dev).context("reading the partition table")?;
        let (gpt, first_usable, last_usable, free_entries) = match &table {
            Table::Gpt(g, _) => {
                let pmbr = mbr::Mbr::read(dev).context("reading protective MBR")?;
                if !pmbr.is_protective() {
                    bail!("hybrid MBR disks are not supported by --non-destructive");
                }
                let entry_blocks = (g.entries.len() as u64)
                    .checked_mul(u64::from(g.entry_size))
                    .context("GPT entry array size overflow")?
                    .div_ceil(bs);
                let min_usable = 2u64
                    .checked_add(entry_blocks)
                    .context("GPT layout overflow")?;
                let max_usable = dev
                    .num_blocks()
                    .checked_sub(1)
                    .and_then(|n| n.checked_sub(entry_blocks))
                    .context("disk too small for GPT")?;
                if g.first_usable < min_usable
                    || g.last_usable > max_usable
                    || g.first_usable > g.last_usable
                {
                    bail!(
                        "invalid GPT usable range {}..={} (valid: {}..={})",
                        g.first_usable,
                        g.last_usable,
                        min_usable,
                        max_usable
                    );
                }
                (
                    true,
                    g.first_usable,
                    g.last_usable,
                    g.entries.iter().filter(|e| !e.is_used()).count(),
                )
            }
            Table::Mbr(m) => {
                let last = dev
                    .num_blocks()
                    .min(1 << 32)
                    .checked_sub(1)
                    .context("disk too small")?;
                (
                    false,
                    1,
                    last,
                    m.entries.iter().filter(|e| !e.is_used()).count(),
                )
            }
        };
        let mut used = Vec::new();
        for p in table.parts().iter().filter(|p| p.blocks > 0) {
            let last = p
                .first_lba
                .checked_add(p.blocks - 1)
                .context("partition extends past 64-bit LBA range")?;
            used.push((p.first_lba, last));
        }
        // The existing data partition: the first exFAT/FAT32 one, as the
        // boot menus will find it.
        let mut kept = None;
        for p in table.data_candidates() {
            // An entry past the end of the disk is not the data partition.
            let Ok(mut slice) = Slice::new(&mut *dev, p.first_lba, p.blocks) else {
                continue;
            };
            if let Ok(kind) = mb_fs::probe(&mut slice) {
                kept = Some((p, kind));
                break;
            }
        }
        // Already done: an ESP (named MBEFI on GPT, or with our MBEFI FAT32
        // volume label) or multiboot's boot log on the data partition.
        if let Some(esp) = table.esp() {
            let ours = esp
                .first_lba
                .checked_mul(bs)
                .and_then(|off| crate::esp::is_ours(dev, off).ok())
                .unwrap_or(false);
            let has_log = match &kept {
                Some((p, _)) => {
                    let mut slice = Slice::new(&mut *dev, p.first_lba, p.blocks)?;
                    let mut f = DataFs::open(&mut slice).context("mounting the data partition")?;
                    f.lookup(mb_journal::PATH).is_ok()
                }
                None => false,
            };
            if esp.name == ESP_NAME || ours || has_log {
                bail!("already a multiboot drive (use `multiboot update` to refresh it)");
            }
        }
        if free_entries == 0 {
            bail!(
                "the {} has no free entry for the ESP",
                if gpt {
                    "GPT"
                } else {
                    "MBR (4 partitions already)"
                }
            );
        }

        let esp_size = esp_size.max(crate::esp::min_size(esp_fs, dev.block_size()));
        if esp_size > crate::esp::max_size(esp_fs) {
            bail!("ESP too large for {}: use --esp-fs fat32", esp_fs.name());
        }
        let esp_blocks = esp_size
            .div_ceil(bs)
            .div_ceil(align)
            .checked_mul(align)
            .context("ESP size too large")?;
        let gaps = free_gaps(&used, first_usable.max(align), last_usable, align);
        // The ESP at the end of a gap, 1 MiB aligned.
        let esp_in = |(first, last): (u64, u64)| {
            let f = last.checked_add(1)?.checked_sub(esp_blocks)? / align * align;
            (f >= first).then_some(f)
        };

        // A new data partition and the ESP, both in free space.
        let new = if free_entries >= 2 {
            let min = (if kept.is_some() {
                MIN_NEW_DATA
            } else {
                MIN_DATA
            }) / bs;
            match best_new_placement(&gaps, esp_in, min) {
                Some((d, e)) if found_first(dev, &table, d)? => Some((d, e)),
                _ => None,
            }
        } else {
            None
        };
        let (data_index, fs, (data_first, data_last), shrink_to, esp_first) = match (new, kept) {
            (Some((d, e)), _) => (None, mb_fs::Kind::ExFat, d, None, e),
            (None, Some((data, fs))) => {
                let data_last = data
                    .first_lba
                    .checked_add(data.blocks - 1)
                    .context("data partition range overflow")?;
                let data_range = (data.first_lba, data_last);
                // The ESP alone in free space: in the last gap it fits.
                if let Some(e) = gaps.iter().rev().find_map(|&g| esp_in(g)) {
                    (Some(data.index), fs, data_range, None, e)
                } else {
                    let (new_last, e) =
                        shrink_tail(dev, &used, data_range, fs, last_usable, esp_blocks, align)?;
                    (Some(data.index), fs, data_range, Some(new_last), e)
                }
            }
            (None, None) => bail!(
                "no exFAT or FAT32 partition to keep, and no room for a new one: \
                 that takes {} MiB of free space{}",
                esp_blocks.saturating_mul(bs).saturating_add(MIN_DATA) / MIB,
                if gpt { "" } else { " and two free MBR entries" }
            ),
        };
        let esp_last = esp_first
            .checked_add(esp_blocks - 1)
            .context("ESP range overflow")?;

        // The BIOS loader goes at LBA 64, up to the first partition (after
        // the GPT entries); it must not overwrite anything there (e.g.
        // another boot loader).
        let mut first = crate::biosboot::first_partition(&table).min(esp_first);
        if data_index.is_none() {
            first = first.min(data_first);
        }
        let bios_blocker = match stage2_sectors {
            None => None,
            Some(n) => crate::biosboot::gap_blocker(dev, &table, first, n)?,
        };
        Ok(Plan {
            gpt,
            fs,
            data_index,
            data_first,
            data_last,
            shrink_to,
            esp_first,
            esp_last,
            esp_fs,
            first_part: first,
            bios_blocker,
        })
    }

    pub fn describe(&self, dev: &impl BlockDevice) -> String {
        let bs = u64::from(dev.block_size());
        let mib = |a: u64, b: u64| (b + 1 - a) * bs / MIB;
        let mut s = format!(
            "disk: {} MiB, {}-byte sectors, {} (kept)\n  {:<7} {:<6} sectors {:>12}..={:<12} {:>9} MiB, {}",
            dev.size() / MIB,
            bs,
            if self.gpt { "GPT" } else { "MBR" },
            if self.data_index.is_none() && self.gpt {
                DATA_NAME
            } else {
                "data"
            },
            self.fs.name(),
            self.data_first,
            self.data_last,
            mib(self.data_first, self.data_last),
            if self.data_index.is_none() {
                "new, in free space"
            } else {
                "files kept"
            },
        );
        if let Some(last) = self.shrink_to {
            s += &format!(
                "\n          shrunk to sectors {:>8}..={:<12} {:>9} MiB (its free tail becomes the ESP)",
                self.data_first,
                last,
                mib(self.data_first, last)
            );
        }
        s += &format!(
            "\n  {ESP_NAME:<7} ESP    sectors {:>12}..={:<12} {:>9} MiB ({}, new{})",
            self.esp_first,
            self.esp_last,
            mib(self.esp_first, self.esp_last),
            self.esp_fs.name(),
            if self.shrink_to.is_none() {
                ", in free space"
            } else {
                ""
            }
        );
        if self.data_index.is_none() {
            s += "\n  other partitions: kept as they are";
        }
        if let Some(why) = &self.bios_blocker {
            s += &format!("\n  no legacy BIOS boot code: {why}");
        }
        s
    }

    /// Applies the plan: shrink, ESP, new data partition, partition table.
    /// The order keeps the disk consistent if interrupted: a smaller file
    /// system inside its old partition, then new file systems in space no
    /// partition uses yet, then the table.
    pub fn apply(
        &self,
        dev: &mut impl BlockDevice,
        efi: &[(String, Vec<u8>)],
        label: &str,
        rnd: &mut Entropy,
    ) -> Result<()> {
        let bs = u64::from(dev.block_size());
        let (esp_serial, esp_guid) = (rnd.u32(), rnd.guid());
        if let Some(last) = self.shrink_to {
            println!("shrinking the {} file system", self.fs);
            let blocks = self.data_last + 1 - self.data_first;
            let mut slice = Slice::new(&mut *dev, self.data_first, blocks)?;
            let mut f = DataFs::open(&mut slice)?;
            let new = f.shrink((last + 1 - self.data_first) * bs)?;
            f.sync()?;
            println!("  {} MiB", new / MIB);
        }
        // Stale signatures (of partitions deleted from this space) first.
        let zero = vec![0u8; MIB as usize];
        println!("formatting ESP (FAT)");
        dev.write_at(self.esp_first * bs, &zero)?;
        let (start, len) = (
            self.esp_first * bs,
            (self.esp_last + 1 - self.esp_first) * bs,
        );
        crate::esp::write(dev, start, len, esp_serial, self.esp_fs, efi)?;
        if self.data_index.is_none() {
            println!("formatting the new data partition ({})", self.fs);
            dev.write_at(self.data_first * bs, &zero)?;
            let mut slice = Slice::new(
                &mut *dev,
                self.data_first,
                self.data_last + 1 - self.data_first,
            )?;
            crate::drive::format_data(
                &mut slice,
                self.fs,
                label,
                None,
                rnd.u32(),
                self.data_first,
            )?;
        }
        println!("updating the partition table");
        match Table::read(dev)? {
            Table::Gpt(mut g, _) => {
                match self.data_index {
                    Some(i) => {
                        if let Some(last) = self.shrink_to {
                            g.entries[i].last_lba = last;
                        }
                    }
                    // Added first: the lowest free entry, before the ESP's.
                    None => {
                        g.add(Partition {
                            type_guid: Guid::BASIC_DATA,
                            unique_guid: rnd.guid(),
                            first_lba: self.data_first,
                            last_lba: self.data_last,
                            attributes: 0,
                            name: DATA_NAME.into(),
                        })?;
                    }
                }
                g.add(Partition {
                    type_guid: Guid::EFI_SYSTEM,
                    unique_guid: esp_guid,
                    first_lba: self.esp_first,
                    last_lba: self.esp_last,
                    attributes: 0,
                    name: ESP_NAME.into(),
                })?;
                // Keep the existing protective MBR (and its boot code).
                g.write(dev, false)?;
                crate::drive::ensure_pmbr_signature(dev)?;
            }
            Table::Mbr(mut m) => {
                let data_index = match self.data_index {
                    Some(i) => {
                        if let Some(last) = self.shrink_to {
                            m.entries[i].blocks = blocks32(self.data_first, last)?;
                        }
                        i
                    }
                    None => m.add(new_mbr_entry(self.fs, self.data_first, self.data_last)?)?,
                };
                // Active, for BIOSes that only boot disks with an active
                // partition (only overwrite an existing active flag when we
                // install multiboot's BIOS boot code).
                let has_active = m.entries.iter().any(|e| e.bootable);
                if self.bios_blocker.is_none() || !has_active {
                    for (i, e) in m.entries.iter_mut().enumerate() {
                        e.bootable = i == data_index;
                    }
                }
                m.add(mbr::Entry {
                    bootable: false,
                    ty: mbr::TYPE_ESP,
                    first_lba: u32::try_from(self.esp_first)?,
                    blocks: blocks32(self.esp_first, self.esp_last)?,
                })?;
                if m.disk_signature == 0 {
                    m.disk_signature = esp_serial | 1;
                }
                m.write(dev)?;
            }
        }
        dev.flush()?;
        Ok(())
    }
}

fn blocks32(first: u64, last: u64) -> Result<u32> {
    u32::try_from(last + 1 - first).context("partition too large for MBR")
}

fn new_mbr_entry(fs: mb_fs::Kind, first: u64, last: u64) -> Result<mbr::Entry> {
    Ok(mbr::Entry {
        bootable: false,
        ty: match fs {
            mb_fs::Kind::ExFat => mbr::TYPE_EXFAT,
            mb_fs::Kind::Fat32 => mbr::TYPE_FAT32_LBA,
        },
        first_lba: u32::try_from(first)?,
        blocks: blocks32(first, last)?,
    })
}

/// The unpartitioned extents of `[lo, hi]` (inclusive block ranges), in
/// disk order, each starting on an `align` boundary. `used`: the
/// partitions' ranges, in any order, overlapping or not.
fn free_gaps(used: &[(u64, u64)], lo: u64, hi: u64, align: u64) -> Vec<(u64, u64)> {
    let mut used = used.to_vec();
    used.sort_unstable();
    let mut gaps = Vec::new();
    // First block not known to be used.
    let mut next = lo;
    let hi_end = hi.saturating_add(1);
    for (first, last) in used.into_iter().chain([(hi_end, hi_end)]) {
        let Some(start) = next.div_ceil(align).checked_mul(align) else {
            break;
        };
        let end = first.min(hi_end);
        if start < end {
            gaps.push((start, end - 1));
        }
        next = next.max(last.saturating_add(1));
    }
    gaps
}

/// A new data partition and the ESP: (data range, ESP first block).
type Placement = ((u64, u64), u64);

/// Where a new data partition (at least `min` blocks) and the ESP go in
/// free space. The data partition takes a
/// whole gap, or what the ESP leaves of it. The ESP after the data
/// partition wins, then the largest data partition.
fn best_new_placement(
    gaps: &[(u64, u64)],
    esp_in: impl Fn((u64, u64)) -> Option<u64>,
    min: u64,
) -> Option<Placement> {
    let mut best: Option<((bool, u64), Placement)> = None;
    let mut consider = |esp_after: bool, data: (u64, u64), esp: u64| {
        let key = (esp_after, data.1 + 1 - data.0);
        if key.1 >= min && best.is_none_or(|(k, _)| key > k) {
            best = Some((key, (data, esp)));
        }
    };
    for (i, &g) in gaps.iter().enumerate() {
        // Both in this gap, the ESP at its end.
        if let Some(e) = esp_in(g)
            && e > g.0
        {
            consider(true, (g.0, e - 1), e);
        }
        // The data partition takes the gap, the ESP goes into another.
        for (j, &h) in gaps.iter().enumerate() {
            if j != i
                && let Some(e) = esp_in(h)
            {
                consider(j > i, g, e);
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Whether the boot menus would take a new data partition at `range` (once
/// formatted) as the data partition: they take the first data candidate
/// with an exFAT or FAT32 file system, and on MBR the new entry may come
/// after an existing one.
fn found_first(dev: &mut impl BlockDevice, table: &Table, range: (u64, u64)) -> Result<bool> {
    let mut t = table.clone();
    match &mut t {
        Table::Gpt(g, _) => {
            g.add(Partition {
                type_guid: Guid::BASIC_DATA,
                unique_guid: Guid::ZERO,
                first_lba: range.0,
                last_lba: range.1,
                attributes: 0,
                name: DATA_NAME.into(),
            })?;
        }
        Table::Mbr(m) => {
            m.add(new_mbr_entry(mb_fs::Kind::ExFat, range.0, range.1)?)?;
        }
    }
    for p in t.data_candidates() {
        if p.first_lba == range.0 {
            return Ok(true);
        }
        if let Ok(mut slice) = Slice::new(&mut *dev, p.first_lba, p.blocks)
            && mb_fs::probe(&mut slice).is_ok()
        {
            return Ok(false);
        }
    }
    Ok(false)
}

/// Room for the ESP in the free tail of the data partition `data`, when it
/// is the last partition: (its new last block, the ESP's first block).
fn shrink_tail(
    dev: &mut impl BlockDevice,
    used: &[(u64, u64)],
    data: (u64, u64),
    fs: mb_fs::Kind,
    last_usable: u64,
    esp_blocks: u64,
    align: u64,
) -> Result<(u64, u64)> {
    let bs = u64::from(dev.block_size());
    let end = used.iter().map(|&(_, l)| l).max().unwrap_or(0);
    // ESP at the end of the disk, 1 MiB aligned.
    let esp_first = last_usable
        .checked_add(1)
        .and_then(|n| n.checked_sub(esp_blocks))
        .context("disk too small")?
        / align
        * align;
    if data.1 != end {
        bail!(
            "no room for the ESP: the {fs} partition is not the last one and no free space \
             holds {} MiB",
            esp_blocks.saturating_mul(bs) / MIB
        );
    }
    if used
        .iter()
        .any(|&(a, b)| (a, b) != data && b >= esp_first && a <= last_usable)
    {
        bail!("cannot shrink data partition: another partition overlaps the ESP range");
    }
    // The data partition is the last one: give up its tail.
    let new_last = esp_first
        .checked_sub(1)
        .filter(|&l| l > data.0)
        .context("the data partition is too small to make room for the ESP")?;
    let mut slice = Slice::new(&mut *dev, data.0, data.1 + 1 - data.0)?;
    let mut f = DataFs::open(&mut slice).context("mounting the data partition")?;
    if f.was_dirty() {
        bail!(
            "the {fs} partition is marked dirty (uncleanly unmounted); \
             run a file system check (fsck/chkdsk) before shrinking it"
        );
    }
    let min = f.min_size()?;
    let room = (new_last + 1 - data.0)
        .checked_mul(bs)
        .context("partition size overflow")?;
    if min > room {
        bail!(
            "not enough free space at the end of the {fs} partition: the ESP needs {} MiB \
             there, but files use it (free the end of the partition, e.g. by copying the \
             last-written files elsewhere and back, or shrink it with a partition editor)",
            esp_blocks.saturating_mul(bs) / MIB
        );
    }
    Ok((new_last, esp_first))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use mb_blockdev::BlockDevice;
    use mb_gpt::mbr::{self, Mbr};
    use mb_gpt::{Gpt, Guid, Partition, Table};

    use super::*;

    const GIB: u64 = 1 << 30;
    /// Sectors per MiB.
    const M: u64 = 2048;

    /// A sparse 512-byte-sector disk: unwritten sectors read as zero.
    struct Sparse {
        blocks: u64,
        map: HashMap<u64, [u8; 512]>,
    }

    impl Sparse {
        fn new(bytes: u64) -> Self {
            Sparse {
                blocks: bytes / 512,
                map: HashMap::new(),
            }
        }
    }

    impl BlockDevice for Sparse {
        fn block_size(&self) -> u32 {
            512
        }
        fn num_blocks(&self) -> u64 {
            self.blocks
        }
        fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> mb_blockdev::Result<()> {
            assert!(lba + buf.len() as u64 / 512 <= self.blocks);
            for (i, b) in buf.chunks_exact_mut(512).enumerate() {
                match self.map.get(&(lba + i as u64)) {
                    Some(s) => b.copy_from_slice(s),
                    None => b.fill(0),
                }
            }
            Ok(())
        }
        fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> mb_blockdev::Result<()> {
            assert!(lba + buf.len() as u64 / 512 <= self.blocks);
            for (i, b) in buf.chunks_exact(512).enumerate() {
                let lba = lba + i as u64;
                if b.iter().all(|&x| x == 0) {
                    self.map.remove(&lba);
                } else {
                    self.map.insert(lba, b.try_into().unwrap());
                }
            }
            Ok(())
        }
    }

    const EFI: &[(&str, &[u8])] = &[("EFI/BOOT/BOOTX64.EFI", b"efi")];

    fn efi() -> Vec<(String, Vec<u8>)> {
        EFI.iter()
            .map(|(p, d)| (p.to_string(), d.to_vec()))
            .collect()
    }

    /// Formats `[first, last]` as exFAT with /keep.txt on it.
    fn user_fs(dev: &mut Sparse, first: u64, last: u64) {
        let mut slice = Slice::new(&mut *dev, first, last + 1 - first).unwrap();
        crate::drive::format_data(&mut slice, mb_fs::Kind::ExFat, "USER", None, 7, first).unwrap();
        let mut f = DataFs::open(&mut slice).unwrap();
        let mut root = f.root();
        f.write_file(&mut root, "keep.txt", b"user data").unwrap();
        f.sync().unwrap();
    }

    fn user_file(dev: &mut Sparse, first: u64, last: u64) -> Vec<u8> {
        let mut slice = Slice::new(&mut *dev, first, last + 1 - first).unwrap();
        let mut f = DataFs::open(&mut slice).unwrap();
        let n = f.lookup("/keep.txt").unwrap();
        f.read_to_vec(&n).unwrap()
    }

    /// A GPT disk with these (entry slot, first, last, type) partitions.
    fn gpt_disk(bytes: u64, parts: &[(usize, u64, u64, Guid)]) -> Sparse {
        let mut dev = Sparse::new(bytes);
        let mut g = Gpt::new(Guid::from_random([1; 16]), 512, dev.blocks);
        for &(slot, first, last, ty) in parts {
            g.entries[slot] = Partition {
                type_guid: ty,
                unique_guid: Guid::from_random([slot as u8 + 2; 16]),
                first_lba: first,
                last_lba: last,
                attributes: 0,
                name: "USER".into(),
            };
        }
        g.write(&mut dev, true).unwrap();
        dev
    }

    fn gpt(dev: &mut Sparse) -> Gpt {
        match Table::read(dev).unwrap() {
            Table::Gpt(g, st) => {
                assert!(st.primary_ok && st.backup_ok);
                g
            }
            Table::Mbr(_) => panic!("MBR"),
        }
    }

    fn install(dev: &mut Sparse) -> Plan {
        let plan = Plan::compute(dev, 64 * MIB, crate::esp::EspFs::Fat32, Some(64)).unwrap();
        plan.apply(dev, &efi(), "MULTIBOOT", &mut Entropy(Some(1)))
            .unwrap();
        plan
    }

    #[test]
    fn gaps() {
        // Unsorted, overlapping (a window inside a partition), one before
        // `lo`, ends unaligned.
        let used = [(5000, 9000), (100, 3000), (6000, 7000), (20_000, 30_000)];
        assert_eq!(
            free_gaps(&used, 2048, 40_000, 2048),
            vec![(4096, 4999), (10_240, 19_999), (30_720, 40_000)]
        );
        assert_eq!(free_gaps(&[], 2048, 4095, 2048), vec![(2048, 4095)]);
        assert_eq!(free_gaps(&[(2048, 4095)], 2048, 4095, 2048), vec![]);
    }

    #[test]
    fn placement_prefers_esp_after_data() {
        let esp = 64 * M;
        let esp_in = |(f, l): (u64, u64)| {
            let e = (l + 1).checked_sub(esp)? / M * M;
            (e >= f).then_some(e)
        };
        // A small gap first, a large one last: both in the large one,
        // rather than the ESP before the data partition.
        let gaps = [(M, 101 * M - 1), (1000 * M, 3000 * M - 1)];
        assert_eq!(
            best_new_placement(&gaps, esp_in, 32 * M),
            Some(((1000 * M, 2936 * M - 1), 2936 * M))
        );
        // A large gap first, a small one last: the whole large gap.
        let gaps = [(M, 2000 * M - 1), (3000 * M, 3100 * M - 1)];
        assert_eq!(
            best_new_placement(&gaps, esp_in, 32 * M),
            Some(((M, 2000 * M - 1), 3036 * M))
        );
        // Too small for both.
        assert_eq!(best_new_placement(&[(M, 90 * M - 1)], esp_in, 32 * M), None);
    }

    /// The question's layout, scaled: free space, then an exFAT partition
    /// in slot 3 up to the end of the disk. A new data partition and the
    /// ESP fill the free space; the exFAT partition is untouched.
    #[test]
    fn gpt_free_space_first() {
        let (first, last) = (3 * GIB / 512, 4 * GIB / 512 - 2049);
        let mut dev = gpt_disk(4 * GIB, &[(2, first, last, Guid::BASIC_DATA)]);
        user_fs(&mut dev, first, last);
        let before = gpt(&mut dev).entries[2].clone();
        let plan = install(&mut dev);
        assert_eq!(plan.data_index, None);
        assert_eq!(plan.shrink_to, None);
        assert_eq!((plan.data_first, plan.esp_last), (M, first - 1));
        assert_eq!(plan.esp_last + 1 - plan.esp_first, 64 * M);
        assert_eq!(plan.first_part, M);
        assert_eq!(plan.bios_blocker, None);
        let g = gpt(&mut dev);
        assert_eq!(g.entries[2], before);
        assert_eq!(g.entries[0].name, DATA_NAME);
        assert_eq!(g.entries[0].type_guid, Guid::BASIC_DATA);
        assert_eq!(
            (g.entries[0].first_lba, g.entries[0].last_lba),
            (M, plan.esp_first - 1)
        );
        assert_eq!(g.entries[1].name, ESP_NAME);
        assert_eq!(g.entries[1].type_guid, Guid::EFI_SYSTEM);
        assert_eq!(user_file(&mut dev, first, last), b"user data");
        // The boot menus and the CLI take the new partition.
        let d = crate::drive::Drive::locate(&mut dev).unwrap();
        assert_eq!(d.data.0, M * 512);
        assert!(crate::esp::is_ours(&mut dev, plan.esp_first * 512).unwrap());
        // A second run sees a multiboot drive.
        assert!(Plan::compute(&mut dev, 64 * MIB, crate::esp::EspFs::Fat32, None).is_err());
    }

    /// Free space for the ESP, not for a data partition worth making next
    /// to the existing one: the ESP alone goes there, nothing is shrunk.
    #[test]
    fn gpt_esp_only_in_free_space() {
        let (first, last) = (513 * M, 4 * GIB / 512 - 2049);
        let mut dev = gpt_disk(4 * GIB, &[(0, first, last, Guid::BASIC_DATA)]);
        user_fs(&mut dev, first, last);
        let plan = install(&mut dev);
        assert_eq!(plan.data_index, Some(0));
        assert_eq!(plan.shrink_to, None);
        assert_eq!((plan.esp_first, plan.esp_last), (449 * M, first - 1));
        let g = gpt(&mut dev);
        assert_eq!(
            (g.entries[0].first_lba, g.entries[0].last_lba),
            (first, last)
        );
        assert_eq!(g.entries[1].name, ESP_NAME);
        assert_eq!(user_file(&mut dev, first, last), b"user data");
    }

    /// No free space: the data partition gives up its tail, as before.
    #[test]
    fn gpt_full_disk_shrinks() {
        let (first, last) = (M, 2 * GIB / 512 - 34);
        let mut dev = gpt_disk(2 * GIB, &[(0, first, last, Guid::BASIC_DATA)]);
        user_fs(&mut dev, first, last);
        let plan = install(&mut dev);
        assert_eq!(plan.data_index, Some(0));
        assert_eq!(plan.shrink_to, Some(plan.esp_first - 1));
        let g = gpt(&mut dev);
        assert_eq!(g.entries[0].last_lba, plan.esp_first - 1);
        assert_eq!(user_file(&mut dev, first, plan.esp_first - 1), b"user data");
    }

    /// No exFAT/FAT32 partition, free space on both sides of another one:
    /// the data partition and the ESP after it, in the larger gap.
    #[test]
    fn gpt_no_data_partition() {
        let linux = Guid::from_random([9; 16]);
        let mut dev = gpt_disk(4 * GIB, &[(0, GIB / 512, 2 * GIB / 512 - 1, linux)]);
        let plan = install(&mut dev);
        assert_eq!(plan.data_index, None);
        assert_eq!(plan.data_first, 2 * GIB / 512);
        assert_eq!(plan.esp_first, plan.data_last + 1);
        let g = gpt(&mut dev);
        assert_eq!(
            (g.entries[1].name.as_str(), g.entries[2].name.as_str()),
            (DATA_NAME, ESP_NAME)
        );
        let d = crate::drive::Drive::locate(&mut dev).unwrap();
        assert_eq!(d.data.0, plan.data_first * 512);
    }

    fn mbr_disk(bytes: u64, parts: &[(usize, u64, u64)]) -> Sparse {
        let mut dev = Sparse::new(bytes);
        let mut m = Mbr::new(0x1234_5678);
        for &(slot, first, last) in parts {
            m.entries[slot] = mbr::Entry {
                bootable: false,
                ty: mbr::TYPE_EXFAT,
                first_lba: first as u32,
                blocks: (last + 1 - first) as u32,
            };
        }
        m.write(&mut dev).unwrap();
        dev
    }

    fn mbr(dev: &mut Sparse) -> Mbr {
        match Table::read(dev).unwrap() {
            Table::Mbr(m) => *m,
            Table::Gpt(..) => panic!("GPT"),
        }
    }

    /// MBR, exFAT partition in the second entry: the new data partition
    /// takes the first, so the boot menus find it first.
    #[test]
    fn mbr_new_data_in_first_entry() {
        let (first, last) = (3 * GIB / 512, 4 * GIB / 512 - 1);
        let mut dev = mbr_disk(4 * GIB, &[(1, first, last)]);
        user_fs(&mut dev, first, last);
        let plan = install(&mut dev);
        assert_eq!(plan.data_index, None);
        let m = mbr(&mut dev);
        assert_eq!(m.entries[0].first_lba as u64, M);
        assert!(m.entries[0].bootable && !m.entries[1].bootable);
        assert_eq!(
            (m.entries[1].first_lba as u64, m.entries[1].blocks as u64),
            (first, last + 1 - first)
        );
        assert_eq!(m.entries[2].ty, mbr::TYPE_ESP);
        assert_eq!(m.disk_signature, 0x1234_5678);
        assert_eq!(user_file(&mut dev, first, last), b"user data");
    }

    /// MBR, exFAT partition in the first entry: a new one would come after
    /// it, so it stays the data partition and only the ESP is added.
    #[test]
    fn mbr_existing_data_first_entry() {
        let (first, last) = (3 * GIB / 512, 4 * GIB / 512 - 1);
        let mut dev = mbr_disk(4 * GIB, &[(0, first, last)]);
        user_fs(&mut dev, first, last);
        let plan = install(&mut dev);
        assert_eq!(plan.data_index, Some(0));
        assert_eq!((plan.shrink_to, plan.esp_last), (None, first - 1));
        let m = mbr(&mut dev);
        assert_eq!(m.entries[1].ty, mbr::TYPE_ESP);
        assert_eq!(user_file(&mut dev, first, last), b"user data");
    }
}
