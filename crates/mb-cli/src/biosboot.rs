//! Legacy BIOS boot code: multiboot's MBR code (stage 1) in sector 0 and
//! the BIOS loader (stage 2, `mb-bios`) in the gap before the first
//! partition. Works with GPT (in the protective MBR) and MBR drives.
use anyhow::{Result, bail};
use mb_blockdev::BlockDevice;

/// First sector of stage 2 (after the GPT entry array, LBA 2..=33).
pub const STAGE2_LBA: u64 = 64;
/// Boot code bytes owned by stage 1; then stage 2 location (8 bytes), the
/// partition window marker (16 bytes), disk signature and table.
const CODE: usize = 416;

/// The BIOS boot code: from `dir` (mbr.bin, stage2.bin) or embedded.
pub fn files(dir: Option<&std::path::Path>) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    if let Some(d) = dir {
        return Ok(Some((
            std::fs::read(d.join("mbr.bin"))?,
            std::fs::read(d.join("stage2.bin"))?,
        )));
    }
    Ok(crate::embedded::EMBEDDED_BIOS.map(|(m, s)| (m.to_vec(), s.to_vec())))
}

/// First block of the first partition of `table` (partition windows lie
/// inside the data partition and do not count); `u64::MAX` without any.
pub fn first_partition(table: &mb_gpt::Table) -> u64 {
    table
        .parts()
        .iter()
        .filter(|p| p.kind != mb_gpt::Kind::Window)
        .map(|p| p.first_lba)
        .min()
        .unwrap_or(u64::MAX)
}

/// Why stage 2 (`sectors` long) cannot go into the gap before the first
/// partition (`first`), if it cannot: it must fit after the GPT entries
/// and before the first partition, and must not overwrite anything there
/// (e.g. another boot loader): the gap must be all zero.
pub fn gap_blocker(
    dev: &mut impl BlockDevice,
    table: &mb_gpt::Table,
    first: u64,
    sectors: u64,
) -> Result<Option<String>> {
    if dev.block_size() != 512 {
        return Ok(Some("4K sectors".into()));
    }
    if sectors == 0 || sectors > u64::from(u16::MAX) {
        return Ok(Some("invalid BIOS stage 2 size".into()));
    }
    let entries_end = match table {
        // Entries at LBA 2 (where `Gpt::write` puts them).
        mb_gpt::Table::Gpt(g, _) => {
            2 + (g.entries.len() as u64 * u64::from(g.entry_size)).div_ceil(512)
        }
        mb_gpt::Table::Mbr(_) => 1,
    };
    if entries_end > STAGE2_LBA
        || STAGE2_LBA
            .checked_add(sectors)
            .is_none_or(|end| end > first)
    {
        return Ok(Some("no room before the first partition".into()));
    }
    let mut s0 = [0u8; 512];
    dev.read_blocks(0, &mut s0)?;
    if s0[..440].iter().any(|&b| b != 0) {
        return Ok(Some("sector 0 already has boot code".into()));
    }
    let mut gap = vec![0u8; (sectors * 512) as usize];
    dev.read_blocks(STAGE2_LBA, &mut gap)?;
    Ok(gap
        .iter()
        .any(|&b| b != 0)
        .then(|| "the gap before the first partition is in use".into()))
}

/// Writes stage 1 and stage 2. `first_lba`: start of the first partition.
pub fn install(
    dev: &mut impl BlockDevice,
    mbr: &[u8],
    stage2: &[u8],
    first_lba: u64,
) -> Result<()> {
    if dev.block_size() != 512 {
        bail!("BIOS boot needs 512-byte sectors");
    }
    if mbr.len() < CODE {
        bail!("invalid stage 1 ({} bytes)", mbr.len());
    }
    let sectors = stage2.len().div_ceil(512) as u64;
    let count = u16::try_from(sectors)
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| anyhow::anyhow!("invalid stage 2 ({} bytes)", stage2.len()))?;
    if STAGE2_LBA
        .checked_add(sectors)
        .is_none_or(|end| end > first_lba)
    {
        bail!("no room for the BIOS loader before the first partition");
    }
    let mut s2 = stage2.to_vec();
    s2.resize(sectors as usize * 512, 0);
    dev.write_blocks(STAGE2_LBA, &s2)?;
    dev.flush()?;
    let mut s0 = vec![0u8; 512];
    dev.read_blocks(0, &mut s0)?;
    s0[..CODE].copy_from_slice(&mbr[..CODE]);
    s0[CODE..CODE + 4].copy_from_slice(&(STAGE2_LBA as u32).to_le_bytes());
    s0[CODE + 4..CODE + 6].copy_from_slice(&count.to_le_bytes());
    s0[CODE + 6..CODE + 8].fill(0);
    s0[510] = 0x55;
    s0[511] = 0xAA;
    dev.write_blocks(0, &s0)?;
    dev.flush()?;
    Ok(())
}

/// Whether multiboot's BIOS boot code is present: (stage 2 sectors).
pub fn installed(dev: &mut impl BlockDevice, mbr: Option<&[u8]>) -> Result<Option<u16>> {
    if dev.block_size() != 512 {
        return Ok(None);
    }
    let mut s0 = vec![0u8; 512];
    dev.read_blocks(0, &mut s0)?;
    let lba = u32::from_le_bytes(s0[CODE..CODE + 4].try_into().unwrap());
    let count = u16::from_le_bytes(s0[CODE + 4..CODE + 6].try_into().unwrap());
    let ours = match mbr {
        Some(m) => s0[..CODE] == m[..CODE],
        None => u64::from(lba) == STAGE2_LBA && count > 0 && s0[0] == 0xFA,
    };
    Ok(ours.then_some(count))
}
