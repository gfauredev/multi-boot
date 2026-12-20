//! The EFI System Partition: a FAT32 volume holding only our files, so it is
//! always (re)written whole, deterministically (same layout and timestamps
//! for the same files), with `mb_fat` as the data partition is.
use anyhow::{Context, Result};
use mb_blockdev::{BlockDevice, ReadAt, Slice};
use mb_fat::{Fat32, FormatOptions};

/// Volume label; [`is_ours`] recognizes multiboot's ESPs by it.
const LABEL: &str = "MBEFI";
/// 2026-01-01 00:00, DOS date << 16 | DOS time: every entry's timestamp.
const TIMESTAMP: u32 = (((2026 - 1980) << 9) | (1 << 5) | 1) << 16;

/// Smallest ESP size (bytes) that can hold a valid FAT32 volume with
/// one-sector clusters: 65525 clusters, two FATs, the reserved sectors
/// and the padding that aligns the data area (64 KiB below 64 MiB).
pub fn min_size(sector: u32) -> u64 {
    let s = u64::from(sector);
    let fat = (65_525u64 + 2) * 4;
    (65_525 + 64) * s + 32 * s + 2 * fat.div_ceil(s) * s + (64 << 10)
}

/// Formats the ESP at `[start, start+len)` and writes `files` (paths such
/// as `EFI/BOOT/BOOTX64.EFI`), in order.
pub fn write(
    dev: &mut impl BlockDevice,
    start: u64,
    len: u64,
    volume_id: u32,
    files: &[(String, Vec<u8>)],
) -> Result<()> {
    let bs = dev.block_size();
    let mut slice = Slice::new(&mut *dev, start / u64::from(bs), len / u64::from(bs))?;
    mb_fat::format(
        &mut slice,
        &FormatOptions {
            cluster_size: Some(bs),
            label: LABEL.into(),
            serial: volume_id,
            partition_offset: start / u64::from(bs),
            timestamp: TIMESTAMP,
        },
    )
    .map_err(|e| match e {
        mb_fat::Error::TooSmall => anyhow::anyhow!(
            "ESP too small for FAT32: at least {} MiB needed",
            min_size(bs).div_ceil(1 << 20)
        ),
        e => e.into(),
    })?;
    let mut fs = Fat32::open(slice)?;
    fs.timestamp = TIMESTAMP;
    for (path, content) in files {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        let mut d = fs.mkdir_all(dir)?;
        fs.write_file(&mut d, name, content)
            .with_context(|| format!("ESP: writing {path}"))?;
    }
    fs.sync()?;
    Ok(())
}

/// Whether the FAT32 volume at `start` is an ESP multiboot wrote (see
/// [`write`]: volume label `MBEFI`), so that it may be rewritten whole.
pub fn is_ours(dev: &mut impl BlockDevice, start: u64) -> Result<bool> {
    let mut bs = [0u8; 512];
    dev.read_at(start, &mut bs)?;
    Ok(bs[510] == 0x55
        && bs[511] == 0xAA
        && &bs[82..90] == b"FAT32   "
        && &bs[71..82] == b"MBEFI      ")
}

/// Whether the partition at `start` holds no FAT file system at all (no
/// boot sector signature, or not FAT): what an interrupted [`write`]
/// leaves. Rewriting it destroys nothing.
pub fn is_unformatted(dev: &mut impl BlockDevice, start: u64) -> Result<bool> {
    let mut bs = [0u8; 512];
    dev.read_at(start, &mut bs)?;
    let signed = bs[510] == 0x55 && bs[511] == 0xAA;
    let fat = &bs[82..87] == b"FAT32" || &bs[54..59] == b"FAT12" || &bs[54..59] == b"FAT16";
    Ok(!(signed && fat))
}

/// Lists the files of `\\EFI\\BOOT` (name, size).
pub fn list_boot(dev: &mut impl BlockDevice, start: u64, len: u64) -> Result<Vec<(String, u64)>> {
    let bs = u64::from(dev.block_size());
    let mut fs = Fat32::open(Slice::new(&mut *dev, start / bs, len / bs)?)?;
    let boot = fs.lookup("/EFI/BOOT").context("no \\EFI\\BOOT directory")?;
    Ok(fs
        .read_dir(&boot)?
        .into_iter()
        .filter(|n| !n.is_dir())
        .map(|n| (n.name, n.data_length))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mb_blockdev::RamDevice;

    #[test]
    fn deterministic_and_ours() {
        let files = vec![
            ("EFI/BOOT/BOOTX64.EFI".to_string(), vec![1u8; 70_000]),
            ("EFI/BOOT/grubx64.efi".to_string(), vec![2u8; 1000]),
            ("ENROLLME.CER".to_string(), vec![3u8; 900]),
        ];
        let start = 2048 * 512;
        let len = 64 << 20;
        let make = || {
            let mut dev = RamDevice::zeroed(512, (start + len) / 512 + 1);
            write(&mut dev, start, len, 0x1234_5678, &files).unwrap();
            dev
        };
        let mut a = make();
        let mut b = make();
        let (mut x, mut y) = (vec![0u8; len as usize], vec![0u8; len as usize]);
        a.read_at(start, &mut x).unwrap();
        b.read_at(start, &mut y).unwrap();
        assert!(x == y, "same files, same bytes");
        assert!(is_ours(&mut a, start).unwrap());
        assert!(!is_ours(&mut a, 0).unwrap());
        let mut l = list_boot(&mut a, start, len).unwrap();
        l.sort();
        assert_eq!(
            l,
            vec![("BOOTX64.EFI".into(), 70_000), ("grubx64.efi".into(), 1000)]
        );
        // Rewriting with fewer files leaves only those.
        write(&mut a, start, len, 1, &files[..1]).unwrap();
        assert_eq!(list_boot(&mut a, start, len).unwrap().len(), 1);
        // Too small.
        let mut d = RamDevice::zeroed(512, 2 * 2048 * 16);
        let e = write(&mut d, 0, 16 << 20, 1, &files).unwrap_err();
        assert!(format!("{e}").contains("ESP too small"), "{e}");
        let mut d = RamDevice::zeroed(512, min_size(512) / 512);
        write(&mut d, 0, min_size(512), 1, &files).unwrap();
    }
}
