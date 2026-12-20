//! The EFI System Partition: a FAT volume holding only our files, so it is
//! always (re)written whole, deterministically (same layout and timestamps
//! for the same files). FAT16 by default (16 MiB: room for the Secure Boot
//! chain several times over, valid with 512-byte and 4 KiB sectors alike);
//! FAT32 on request (at least 33 MiB, about 260 MiB with 4 KiB sectors), as
//! older drives have it. An update keeps the type it finds.
use anyhow::{Context, Result};
use mb_blockdev::{BlockDevice, ReadAt, Slice};
use mb_fat::fat16::{self, Fat16};
use mb_fat::{Fat32, FormatOptions};

/// Volume label; [`is_ours`] recognizes multiboot's ESPs by it.
const LABEL: &str = "MBEFI";
/// 2026-01-01 00:00, DOS date << 16 | DOS time: every entry's timestamp.
const TIMESTAMP: u32 = (((2026 - 1980) << 9) | (1 << 5) | 1) << 16;
const MIB: u64 = 1 << 20;

/// The ESP's file system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum EspFs {
    Fat16,
    Fat32,
}

impl EspFs {
    /// The size `install` gives the ESP by default.
    pub fn default_size(self) -> u64 {
        match self {
            EspFs::Fat16 => 16 * MIB,
            EspFs::Fat32 => 64 * MIB,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            EspFs::Fat16 => "FAT16",
            EspFs::Fat32 => "FAT32",
        }
    }
}

/// Smallest ESP size (bytes) of this type with `sector`-byte sectors.
pub fn min_size(fs: EspFs, sector: u32) -> u64 {
    match fs {
        EspFs::Fat16 => fat16::min_size(sector),
        EspFs::Fat32 => {
            // 65525 one-sector clusters, two FATs, the reserved sectors
            // and the padding that aligns the data area (64 KiB below
            // 64 MiB).
            let s = u64::from(sector);
            let fat = (65_525u64 + 2) * 4;
            (65_525 + 64) * s + 32 * s + 2 * fat.div_ceil(s) * s + (64 << 10)
        }
    }
}

/// Largest ESP size (bytes) of this type: FAT16 stops at 2 GiB.
pub fn max_size(fs: EspFs) -> u64 {
    match fs {
        EspFs::Fat16 => 2048 * MIB - MIB,
        EspFs::Fat32 => u64::MAX,
    }
}

/// A device that keeps nothing: [`fits`] writes the volume there.
struct Sink {
    block: u32,
    blocks: u64,
}

impl BlockDevice for Sink {
    fn block_size(&self) -> u32 {
        self.block
    }
    fn num_blocks(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&mut self, _lba: u64, buf: &mut [u8]) -> mb_blockdev::Result<()> {
        buf.fill(0);
        Ok(())
    }
    fn write_blocks(&mut self, _lba: u64, _buf: &[u8]) -> mb_blockdev::Result<()> {
        Ok(())
    }
}

fn too_small(len: u64, files: &[(String, Vec<u8>)]) -> anyhow::Error {
    let total: u64 = files.iter().map(|(_, d)| d.len() as u64).sum();
    anyhow::anyhow!(
        "these files ({:.1} MiB) do not fit the ESP ({} MiB); nothing was written. \
         A larger ESP needs a new install (install --esp-size)",
        total as f64 / MIB as f64,
        len / MIB
    )
}

/// Checks, without writing anything, that `files` fit an ESP of `len`
/// bytes of this type.
pub fn fits(fs: EspFs, sector: u32, len: u64, files: &[(String, Vec<u8>)]) -> Result<()> {
    let blocks = len / u64::from(sector);
    match fs {
        EspFs::Fat16 => {
            let mut sink = Sink {
                block: sector,
                blocks,
            };
            write16(&mut sink, 0, 0, files).map_err(|e| match e {
                mb_fat::Error::NoSpace => too_small(len, files),
                e => size_error(fs, sector, e),
            })
        }
        EspFs::Fat32 => {
            // Each file in whole clusters (the formatter's for this size),
            // a cluster per directory, a margin for the FATs.
            if len < min_size(fs, sector) {
                return Err(size_error(fs, sector, mb_fat::Error::TooSmall));
            }
            let cs = u64::from(mb_fat::default_cluster_size(len).max(sector));
            let need: u64 = files
                .iter()
                .map(|(_, d)| (d.len() as u64).div_ceil(cs) * cs + cs)
                .sum::<u64>()
                + len / 64;
            if need > len {
                return Err(too_small(len, files));
            }
            Ok(())
        }
    }
}

fn size_error(fs: EspFs, sector: u32, e: mb_fat::Error) -> anyhow::Error {
    match e {
        mb_fat::Error::TooSmall => anyhow::anyhow!(
            "ESP too small for {}: at least {} MiB needed",
            fs.name(),
            min_size(fs, sector).div_ceil(MIB)
        ),
        e => anyhow::Error::from(e).context(format!("ESP ({})", fs.name())),
    }
}

fn write16(
    dev: &mut impl BlockDevice,
    partition_offset: u64,
    volume_id: u32,
    files: &[(String, Vec<u8>)],
) -> mb_fat::Result<()> {
    let list: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    fat16::write_volume(
        dev,
        &FormatOptions {
            cluster_size: None,
            label: LABEL.into(),
            serial: volume_id,
            partition_offset,
            timestamp: TIMESTAMP,
        },
        &list,
    )
}

/// Formats the ESP at `[start, start+len)` with `fs` and writes `files`
/// (paths such as `EFI/BOOT/BOOTX64.EFI`), in order. Files that do not fit
/// fail before anything is written.
pub fn write(
    dev: &mut impl BlockDevice,
    start: u64,
    len: u64,
    volume_id: u32,
    fs: EspFs,
    files: &[(String, Vec<u8>)],
) -> Result<()> {
    let bs = dev.block_size();
    fits(fs, bs, len, files)?;
    let mut slice = Slice::new(&mut *dev, start / u64::from(bs), len / u64::from(bs))?;
    let offset = start / u64::from(bs);
    if fs == EspFs::Fat16 {
        return write16(&mut slice, offset, volume_id, files).map_err(|e| size_error(fs, bs, e));
    }
    mb_fat::format(
        &mut slice,
        &FormatOptions {
            cluster_size: Some(bs),
            label: LABEL.into(),
            serial: volume_id,
            partition_offset: offset,
            timestamp: TIMESTAMP,
        },
    )
    .map_err(|e| size_error(fs, bs, e))?;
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

/// The type of the ESP multiboot wrote at `start` (see [`write`]: volume
/// label `MBEFI`), if it is one, so that it may be rewritten whole.
pub fn ours(dev: &mut impl BlockDevice, start: u64) -> Result<Option<EspFs>> {
    let mut bs = [0u8; 512];
    dev.read_at(start, &mut bs)?;
    if bs[510] != 0x55 || bs[511] != 0xAA {
        return Ok(None);
    }
    if &bs[82..90] == b"FAT32   " && &bs[71..82] == b"MBEFI      " {
        return Ok(Some(EspFs::Fat32));
    }
    if &bs[54..62] == b"FAT16   " && &bs[43..54] == b"MBEFI      " && fat16::is_fat16(&bs) {
        return Ok(Some(EspFs::Fat16));
    }
    Ok(None)
}

/// Whether the ESP at `start` is one multiboot wrote.
pub fn is_ours(dev: &mut impl BlockDevice, start: u64) -> Result<bool> {
    Ok(ours(dev, start)?.is_some())
}

/// The type to rewrite the ESP at `start` with: the one it has, else (an
/// interrupted write left no file system) FAT16 if the partition can hold
/// it, else FAT32.
pub fn rewrite_fs(dev: &mut impl BlockDevice, start: u64, len: u64) -> Result<EspFs> {
    Ok(match ours(dev, start)? {
        Some(fs) => fs,
        None if len <= max_size(EspFs::Fat16)
            && len >= min_size(EspFs::Fat16, dev.block_size()) =>
        {
            EspFs::Fat16
        }
        None => EspFs::Fat32,
    })
}

/// The volume serial number of the ESP at `start` (0 if it has no FAT).
pub fn volume_id(dev: &mut impl BlockDevice, start: u64) -> Result<u32> {
    let mut bs = [0u8; 512];
    dev.read_at(start, &mut bs)?;
    let at = |o: usize| u32::from_le_bytes(bs[o..o + 4].try_into().unwrap());
    Ok(if &bs[82..87] == b"FAT32" {
        at(67)
    } else if &bs[54..59] == b"FAT16" || &bs[54..59] == b"FAT12" {
        at(39)
    } else {
        0
    })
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

/// Lists the files of `\\EFI\\BOOT` (name, size), and the ESP's type.
pub fn list_boot(
    dev: &mut impl BlockDevice,
    start: u64,
    len: u64,
) -> Result<(EspFs, Vec<(String, u64)>)> {
    let bs = u64::from(dev.block_size());
    let mut slice = Slice::new(&mut *dev, start / bs, len / bs)?;
    let mut first = vec![0u8; bs as usize];
    slice.read_blocks(0, &mut first)?;
    let (fs, nodes) = if fat16::is_fat16(&first) {
        let mut fs = Fat16::open(slice)?;
        let nodes = fs
            .read_dir("/EFI/BOOT")
            .context("no \\EFI\\BOOT directory")?;
        (EspFs::Fat16, nodes)
    } else {
        let mut fs = Fat32::open(slice)?;
        let boot = fs.lookup("/EFI/BOOT").context("no \\EFI\\BOOT directory")?;
        (EspFs::Fat32, fs.read_dir(&boot)?)
    };
    Ok((
        fs,
        nodes
            .into_iter()
            .filter(|n| !n.is_dir())
            .map(|n| (n.name, n.data_length))
            .collect(),
    ))
}

/// The contents of every file of the ESP at `start` (path, data).
#[cfg(test)]
pub fn read_all(
    dev: &mut impl BlockDevice,
    start: u64,
    len: u64,
) -> Result<Vec<(String, Vec<u8>)>> {
    let bs = u64::from(dev.block_size());
    let mut slice = Slice::new(&mut *dev, start / bs, len / bs)?;
    let mut first = vec![0u8; bs as usize];
    slice.read_blocks(0, &mut first)?;
    let mut out = Vec::new();
    if fat16::is_fat16(&first) {
        let mut fs = Fat16::open(slice)?;
        let mut stack = vec![String::new()];
        while let Some(dir) = stack.pop() {
            for n in fs.read_dir(&dir)? {
                let path = if dir.is_empty() {
                    n.name.clone()
                } else {
                    format!("{dir}/{}", n.name)
                };
                if n.is_dir() {
                    stack.push(path);
                } else {
                    out.push((path, fs.read_file(&n)?));
                }
            }
        }
    } else {
        let mut fs = Fat32::open(slice)?;
        let mut stack = vec![(String::new(), fs.root())];
        while let Some((dir, node)) = stack.pop() {
            for n in fs.read_dir(&node)? {
                let path = if dir.is_empty() {
                    n.name.clone()
                } else {
                    format!("{dir}/{}", n.name)
                };
                if n.is_dir() {
                    stack.push((path, n));
                } else {
                    out.push((path, fs.read_to_vec(&n)?));
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mb_blockdev::RamDevice;

    fn files() -> Vec<(String, Vec<u8>)> {
        vec![
            ("EFI/BOOT/BOOTX64.EFI".to_string(), vec![1u8; 70_000]),
            ("EFI/BOOT/grubx64.efi".to_string(), vec![2u8; 1000]),
            ("ENROLLME.CER".to_string(), vec![3u8; 900]),
        ]
    }

    #[test]
    fn deterministic_and_ours() {
        for (fs, len) in [(EspFs::Fat16, 16 << 20), (EspFs::Fat32, 64 << 20)] {
            let files = files();
            let start = 2048 * 512;
            let make = || {
                let mut dev = RamDevice::zeroed(512, (start + len) / 512 + 1);
                write(&mut dev, start, len, 0x1234_5678, fs, &files).unwrap();
                dev
            };
            let mut a = make();
            let mut b = make();
            let (mut x, mut y) = (vec![0u8; len as usize], vec![0u8; len as usize]);
            a.read_at(start, &mut x).unwrap();
            b.read_at(start, &mut y).unwrap();
            assert!(x == y, "{fs:?}: same files, same bytes");
            assert_eq!(ours(&mut a, start).unwrap(), Some(fs));
            assert!(!is_ours(&mut a, 0).unwrap());
            assert_eq!(volume_id(&mut a, start).unwrap(), 0x1234_5678);
            assert_eq!(rewrite_fs(&mut a, start, len).unwrap(), fs);
            let (got, mut l) = list_boot(&mut a, start, len).unwrap();
            assert_eq!(got, fs);
            l.sort();
            assert_eq!(
                l,
                vec![("BOOTX64.EFI".into(), 70_000), ("grubx64.efi".into(), 1000)]
            );
            let mut want = files.clone();
            want.sort();
            assert_eq!(read_all(&mut a, start, len).unwrap(), want);
            // Rewriting with fewer files leaves only those.
            write(&mut a, start, len, 1, fs, &files[..1]).unwrap();
            assert_eq!(list_boot(&mut a, start, len).unwrap().1.len(), 1);
        }
    }

    #[test]
    fn sizes() {
        let files = files();
        // FAT16: 16 MiB fits both sector sizes, a few MiB 512-byte ones.
        assert!(min_size(EspFs::Fat16, 512) < 3 << 20);
        assert_eq!(min_size(EspFs::Fat16, 4096), 16 << 20);
        for sector in [512u32, 4096] {
            let mut d = RamDevice::zeroed(sector, (16 << 20) / u64::from(sector));
            write(&mut d, 0, 16 << 20, 1, EspFs::Fat16, &files).unwrap();
            assert_eq!(ours(&mut d, 0).unwrap(), Some(EspFs::Fat16));
        }
        let mut d = RamDevice::zeroed(512, min_size(EspFs::Fat16, 512) / 512);
        write(
            &mut d,
            0,
            min_size(EspFs::Fat16, 512),
            1,
            EspFs::Fat16,
            &files,
        )
        .unwrap();
        // FAT32: not in 16 MiB.
        let mut d = RamDevice::zeroed(512, 2 * 2048 * 16);
        let e = write(&mut d, 0, 16 << 20, 1, EspFs::Fat32, &files).unwrap_err();
        assert!(format!("{e}").contains("ESP too small for FAT32"), "{e}");
        let m = min_size(EspFs::Fat32, 512);
        let mut d = RamDevice::zeroed(512, m / 512);
        write(&mut d, 0, m, 1, EspFs::Fat32, &files).unwrap();
    }

    #[test]
    fn files_that_do_not_fit_write_nothing() {
        let len = 3u64 << 20;
        let mut d = RamDevice::zeroed(512, len / 512);
        write(&mut d, 0, len, 7, EspFs::Fat16, &files()).unwrap();
        let mut before = vec![0u8; len as usize];
        d.read_at(0, &mut before).unwrap();
        let big = vec![("EFI/BOOT/BOOTX64.EFI".to_string(), vec![9u8; 5 << 20])];
        let e = write(&mut d, 0, len, 7, EspFs::Fat16, &big).unwrap_err();
        assert!(format!("{e}").contains("do not fit the ESP"), "{e}");
        assert!(fits(EspFs::Fat32, 512, 64 << 20, &big).is_ok());
        let huge = vec![("A".to_string(), vec![0u8; 70 << 20])];
        assert!(fits(EspFs::Fat32, 512, 64 << 20, &huge).is_err());
        let mut after = vec![0u8; len as usize];
        d.read_at(0, &mut after).unwrap();
        assert!(before == after);
        // An interrupted write (no boot sector): rewritten as FAT16.
        d.write_at(0, &[0u8; 512]).unwrap();
        assert!(is_unformatted(&mut d, 0).unwrap());
        assert_eq!(rewrite_fs(&mut d, 0, len).unwrap(), EspFs::Fat16);
        assert_eq!(rewrite_fs(&mut d, 0, 4 << 30).unwrap(), EspFs::Fat32);
    }
}
