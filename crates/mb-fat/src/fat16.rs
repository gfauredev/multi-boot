//! FAT16 volumes for small partitions such as the EFI system partition: a
//! whole volume written at once from a list of files (formatting included),
//! and read back (directory listings, file contents).
//!
//! The volume is laid out deterministically: one reserved sector, two FATs,
//! a 512-entry root directory, then the directories (in the order their
//! paths first appear) and the files (in the order given), each in
//! consecutive clusters. Everything is planned before anything is written:
//! files that do not fit fail with [`Error::NoSpace`] and leave the device
//! untouched. The boot sector is invalidated first and written last, so an
//! interrupted write leaves no file system rather than a broken one.
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use mb_blockdev::{BlockDevice, ReadAt};

use crate::{
    ATTR_DIRECTORY, ATTR_LFN, ATTR_VOLUME_ID, DirScan, ENTRY, Error, Fat32, FormatOptions, Node,
    Result, as_short_name, dos_date_time, lfn_checksum, names_equal, short_alias, valid_long_name,
};

/// Fewest clusters written: FAT16 starts at 4085 clusters, and dosfstools
/// keeps two more to stay clear of implementations that count differently.
pub const MIN_CLUSTERS: u64 = 4087;
/// Most clusters of a FAT16 volume.
pub const MAX_CLUSTERS: u64 = 65_524;
/// Fewest clusters read as FAT16 (fewer: FAT12).
const MIN_CLUSTERS_READ: u64 = 4085;
const RESERVED: u64 = 1;
const FATS: u64 = 2;
const ROOT_ENTRIES: u64 = 512;
/// End of chain written; read: anything from 0xFFF8.
const EOC: u16 = 0xFFFF;
const EOC_MIN: u16 = 0xFFF8;

/// Volume layout, in sectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Geometry {
    bps: u64,
    spc: u64,
    reserved: u64,
    fats: u64,
    fat: u64,
    root: u64,
    clusters: u64,
}

impl Geometry {
    fn data_start(&self) -> u64 {
        self.reserved + self.fats * self.fat + self.root
    }
    fn cluster_bytes(&self) -> u64 {
        self.spc * self.bps
    }
    fn cluster_offset(&self, c: u64) -> u64 {
        (self.data_start() + (c - 2) * self.spc) * self.bps
    }
}

/// Cluster size of Microsoft's FAT16 table (fatgen103) for a volume of
/// `bytes`: 1 KiB up to 16 MB, then doubling up to 32 KiB for 2 GiB.
pub fn default_cluster_size(bytes: u64) -> u32 {
    match bytes / 512 {
        s if s <= 32_680 => 1024,
        s if s <= 262_144 => 2048,
        s if s <= 524_288 => 4096,
        s if s <= 1_048_576 => 8192,
        s if s <= 2_097_152 => 16384,
        _ => 32768,
    }
}

/// Smallest FAT16 volume (bytes) with `sector`-byte sectors (one-sector
/// clusters, [`MIN_CLUSTERS`]).
pub fn min_size(sector: u32) -> u64 {
    let bps = u64::from(sector);
    let fat = ((MIN_CLUSTERS + 2) * 2).div_ceil(bps);
    (RESERVED + FATS * fat + root_sectors(bps) + MIN_CLUSTERS) * bps
}

fn root_sectors(bps: u64) -> u64 {
    (ROOT_ENTRIES * ENTRY as u64).div_ceil(bps)
}

/// The layout of a `total`-sector volume with `cs`-byte clusters.
fn layout(bps: u64, total: u64, cs: u64) -> Result<Geometry> {
    let spc = cs / bps;
    let root = root_sectors(bps);
    // The smallest FAT covering the clusters left beside it (at most 256
    // sectors for FAT16's 65,536 entries).
    let mut fat = 1u64;
    loop {
        let data = total
            .checked_sub(RESERVED + FATS * fat + root)
            .ok_or(Error::TooSmall)?;
        if ((data / spc + 2) * 2).div_ceil(bps) <= fat {
            break;
        }
        fat += 1;
    }
    let clusters = (total - RESERVED - FATS * fat - root) / spc;
    Ok(Geometry {
        bps,
        spc,
        reserved: RESERVED,
        fats: FATS,
        fat,
        root,
        clusters,
    })
}

/// The layout for `dev`: the requested cluster size, else the default one,
/// halved while there are too few clusters.
fn geometry(bps: u32, total: u64, cluster_size: Option<u32>) -> Result<Geometry> {
    if !bps.is_power_of_two() || !(512..=4096).contains(&bps) {
        return Err(Error::Invalid("unsupported sector size"));
    }
    if total > u64::from(u32::MAX) {
        return Err(Error::Invalid("volume too large for FAT16"));
    }
    let bps64 = u64::from(bps);
    let mut cs = u64::from(
        cluster_size
            .unwrap_or_else(|| default_cluster_size(total * bps64))
            .max(bps),
    );
    if !cs.is_power_of_two() || cs > 32 * 1024 {
        return Err(Error::Invalid("unsupported cluster size"));
    }
    loop {
        let g = layout(bps64, total, cs)?;
        if g.clusters >= MIN_CLUSTERS {
            if g.clusters > MAX_CLUSTERS {
                return Err(Error::Invalid(
                    "too many clusters for FAT16: use larger clusters (at most 2 GiB)",
                ));
            }
            return Ok(g);
        }
        if cluster_size.is_some() || cs == bps64 {
            return Err(Error::TooSmall);
        }
        cs /= 2;
    }
}

/// A directory being planned: its name, parent and children (indices into
/// the directory and file lists).
struct PlanDir {
    name: String,
    parent: usize,
    dirs: Vec<usize>,
    files: Vec<usize>,
    /// (index in the parent's children order, is a directory) for listing order.
    order: Vec<(bool, usize)>,
    first_cluster: u64,
    clusters: u64,
}

/// A child's directory entries: its long name entries (none for an 8.3
/// name), then its short name and NT case flags.
type EntrySet = (Vec<[u8; 32]>, [u8; 11], u8);

/// The entry set of `name`, its short alias avoiding the names in `taken`
/// (to which it is added).
fn entry_set(name: &str, taken: &mut Vec<[u8; 11]>) -> Result<EntrySet> {
    if !valid_long_name(name) {
        return Err(Error::InvalidName);
    }
    let (short, case, long) = match as_short_name(name) {
        Some((s, c)) => (s, c, false),
        None => (short_alias(name, taken), 0, true),
    };
    taken.push(short);
    let mut out = Vec::new();
    if long {
        let units: Vec<u16> = name.encode_utf16().collect();
        let n = units.len().div_ceil(13);
        let sum = lfn_checksum(&short);
        let pos = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        for seq in (1..=n).rev() {
            let mut e = [0u8; 32];
            e[0] = seq as u8 | if seq == n { 0x40 } else { 0 };
            e[11] = ATTR_LFN;
            e[13] = sum;
            for (k, &p) in pos.iter().enumerate() {
                let i = (seq - 1) * 13 + k;
                let u = match i.cmp(&units.len()) {
                    core::cmp::Ordering::Less => units[i],
                    core::cmp::Ordering::Equal => 0,
                    core::cmp::Ordering::Greater => 0xFFFF,
                };
                e[p..p + 2].copy_from_slice(&u.to_le_bytes());
            }
            out.push(e);
        }
    }
    Ok((out, short, case))
}

fn short_entry(name: [u8; 11], case: u8, attr: u8, cluster: u64, size: u32, ts: u32) -> [u8; 32] {
    let (date, time) = dos_date_time(ts);
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(&name);
    e[11] = attr;
    e[12] = case;
    e[14..16].copy_from_slice(&time.to_le_bytes());
    e[16..18].copy_from_slice(&date.to_le_bytes());
    e[18..20].copy_from_slice(&date.to_le_bytes());
    e[22..24].copy_from_slice(&time.to_le_bytes());
    e[24..26].copy_from_slice(&date.to_le_bytes());
    e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    e[28..32].copy_from_slice(&size.to_le_bytes());
    e
}

fn label_bytes(label: &str) -> Result<[u8; 11]> {
    let mut l = [b' '; 11];
    let up = label.to_ascii_uppercase();
    if up.len() > 11 || !up.bytes().all(|c| c.is_ascii_graphic() || c == b' ') {
        return Err(Error::InvalidName);
    }
    if up.is_empty() {
        l.copy_from_slice(b"NO NAME    ");
    } else {
        l[..up.len()].copy_from_slice(up.as_bytes());
    }
    Ok(l)
}

/// Writes a FAT16 volume holding `files` (`/`-separated paths, such as
/// `EFI/BOOT/BOOTX64.EFI`, and contents) on the whole of `dev`. Fails
/// without writing anything if they do not fit ([`Error::NoSpace`]) or the
/// device cannot hold FAT16 ([`Error::TooSmall`]).
pub fn write_volume<D: BlockDevice>(
    dev: &mut D,
    opts: &FormatOptions,
    files: &[(&str, &[u8])],
) -> Result<()> {
    let g = geometry(dev.block_size(), dev.num_blocks(), opts.cluster_size)?;
    let label = label_bytes(&opts.label)?;
    let ts = opts.timestamp;
    let cs = g.cluster_bytes();

    // The tree.
    let mut dirs = vec![PlanDir {
        name: String::new(),
        parent: 0,
        dirs: Vec::new(),
        files: Vec::new(),
        order: Vec::new(),
        first_cluster: 0,
        clusters: 0,
    }];
    let child_named = |dirs: &[PlanDir], d: usize, name: &str| -> Option<(bool, usize)> {
        dirs[d]
            .dirs
            .iter()
            .find(|&&c| names_equal(&dirs[c].name, name))
            .map(|&c| (true, c))
            .or_else(|| {
                dirs[d]
                    .files
                    .iter()
                    .find(|&&f| names_equal(files[f].0.rsplit('/').next().unwrap_or(""), name))
                    .map(|&f| (false, f))
            })
    };
    for (i, (path, data)) in files.iter().enumerate() {
        if data.len() as u64 > u64::from(u32::MAX) {
            return Err(Error::TooLarge);
        }
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let (name, dir_parts) = parts.split_last().ok_or(Error::InvalidName)?;
        let mut d = 0;
        for part in dir_parts {
            d = match child_named(&dirs, d, part) {
                Some((true, c)) => c,
                Some((false, _)) => return Err(Error::NotADirectory),
                None => {
                    let c = dirs.len();
                    dirs.push(PlanDir {
                        name: String::from(*part),
                        parent: d,
                        dirs: Vec::new(),
                        files: Vec::new(),
                        order: Vec::new(),
                        first_cluster: 0,
                        clusters: 0,
                    });
                    dirs[d].dirs.push(c);
                    dirs[d].order.push((true, c));
                    c
                }
            };
        }
        if child_named(&dirs, d, name).is_some() {
            return Err(Error::Exists);
        }
        dirs[d].files.push(i);
        dirs[d].order.push((false, i));
    }

    // Each directory's entries (without clusters yet): per child, its long
    // name entries and (short name, case).
    let mut sets: Vec<Vec<EntrySet>> = Vec::new();
    for d in 0..dirs.len() {
        let mut taken: Vec<[u8; 11]> = dirs[d]
            .order
            .iter()
            .filter_map(|&(is_dir, k)| {
                let n = if is_dir {
                    dirs[k].name.as_str()
                } else {
                    files[k].0.rsplit('/').next().unwrap_or("")
                };
                as_short_name(n).map(|(s, _)| s)
            })
            .collect();
        let mut set = Vec::new();
        for &(is_dir, k) in &dirs[d].order {
            let n = if is_dir {
                dirs[k].name.as_str()
            } else {
                files[k].0.rsplit('/').next().unwrap_or("")
            };
            set.push(entry_set(n, &mut taken)?);
        }
        sets.push(set);
    }
    let count = |d: usize| -> u64 {
        sets[d]
            .iter()
            .map(|(l, _, _)| l.len() as u64 + 1)
            .sum::<u64>()
            + if d == 0 { 1 } else { 2 }
    };
    if count(0) > ROOT_ENTRIES {
        return Err(Error::NoSpace);
    }

    // Clusters: directories, then files, consecutively from cluster 2.
    let mut next = 2u64;
    for (d, dir) in dirs.iter_mut().enumerate().skip(1) {
        dir.clusters = (count(d) * ENTRY as u64).div_ceil(cs).max(1);
        dir.first_cluster = next;
        next += dir.clusters;
    }
    let mut file_first = vec![0u64; files.len()];
    for (i, (_, data)) in files.iter().enumerate() {
        let n = (data.len() as u64).div_ceil(cs);
        if n > 0 {
            file_first[i] = next;
            next += n;
        }
    }
    if next - 2 > g.clusters {
        return Err(Error::NoSpace);
    }

    // The FAT.
    let mut fat = vec![0u8; (g.fat * g.bps) as usize];
    let mut set_fat = |c: u64, v: u16| {
        fat[c as usize * 2..c as usize * 2 + 2].copy_from_slice(&v.to_le_bytes());
    };
    set_fat(0, 0xFFF8);
    // Clean shutdown, no disk error.
    set_fat(1, 0xFFFF);
    let mut chain = |first: u64, n: u64| {
        for c in first..first + n {
            set_fat(
                c,
                if c + 1 < first + n {
                    (c + 1) as u16
                } else {
                    EOC
                },
            );
        }
    };
    for dir in dirs.iter().skip(1) {
        chain(dir.first_cluster, dir.clusters);
    }
    for (i, (_, data)) in files.iter().enumerate() {
        if file_first[i] != 0 {
            chain(file_first[i], (data.len() as u64).div_ceil(cs));
        }
    }

    // Directory contents.
    let dir_bytes = |d: usize| -> Vec<u8> {
        let len = if d == 0 {
            g.root * g.bps
        } else {
            dirs[d].clusters * cs
        };
        let mut b = Vec::with_capacity(len as usize);
        if d == 0 {
            if !opts.label.is_empty() {
                b.extend_from_slice(&short_entry(label, 0, ATTR_VOLUME_ID, 0, 0, ts));
            }
        } else {
            let mut dot = [b' '; 11];
            dot[0] = b'.';
            b.extend_from_slice(&short_entry(
                dot,
                0,
                ATTR_DIRECTORY,
                dirs[d].first_cluster,
                0,
                ts,
            ));
            dot[1] = b'.';
            let parent = dirs[d].parent;
            b.extend_from_slice(&short_entry(
                dot,
                0,
                ATTR_DIRECTORY,
                dirs[parent].first_cluster,
                0,
                ts,
            ));
        }
        for (&(is_dir, k), (long, short, case)) in dirs[d].order.iter().zip(&sets[d]) {
            for e in long {
                b.extend_from_slice(e);
            }
            let e = if is_dir {
                short_entry(*short, *case, ATTR_DIRECTORY, dirs[k].first_cluster, 0, ts)
            } else {
                short_entry(*short, *case, 0, file_first[k], files[k].1.len() as u32, ts)
            };
            b.extend_from_slice(&e);
        }
        b.resize(len as usize, 0);
        b
    };

    // Boot sector.
    let bps = g.bps as usize;
    let total = dev.num_blocks();
    let mut bs = vec![0u8; bps];
    bs[..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
    bs[3..11].copy_from_slice(b"MSWIN4.1");
    bs[11..13].copy_from_slice(&(g.bps as u16).to_le_bytes());
    bs[13] = g.spc as u8;
    bs[14..16].copy_from_slice(&(g.reserved as u16).to_le_bytes());
    bs[16] = g.fats as u8;
    bs[17..19].copy_from_slice(&(ROOT_ENTRIES as u16).to_le_bytes());
    if total < 0x1_0000 {
        bs[19..21].copy_from_slice(&(total as u16).to_le_bytes());
    } else {
        bs[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    }
    bs[21] = 0xF8;
    bs[22..24].copy_from_slice(&(g.fat as u16).to_le_bytes());
    bs[24..26].copy_from_slice(&63u16.to_le_bytes());
    bs[26..28].copy_from_slice(&255u16.to_le_bytes());
    bs[28..32]
        .copy_from_slice(&(opts.partition_offset.min(u64::from(u32::MAX)) as u32).to_le_bytes());
    bs[36] = 0x80;
    bs[38] = 0x29;
    bs[39..43].copy_from_slice(&opts.serial.to_le_bytes());
    bs[43..54].copy_from_slice(&label);
    bs[54..62].copy_from_slice(b"FAT16   ");
    // Not bootable: `int 18h` (boot failure) if started anyway.
    bs[62..64].copy_from_slice(&[0xCD, 0x18]);
    bs[510] = 0x55;
    bs[511] = 0xAA;
    if bps > 512 {
        bs[bps - 2] = 0x55;
        bs[bps - 1] = 0xAA;
    }

    // Writing: no file system until the boot sector, last.
    dev.write_blocks(0, &vec![0u8; bps])?;
    dev.flush()?;
    for (i, (_, data)) in files.iter().enumerate() {
        if file_first[i] != 0 {
            let mut buf = data.to_vec();
            buf.resize((data.len() as u64).div_ceil(cs) as usize * cs as usize, 0);
            dev.write_at(g.cluster_offset(file_first[i]), &buf)?;
        }
    }
    for (d, dir) in dirs.iter().enumerate().skip(1) {
        dev.write_at(g.cluster_offset(dir.first_cluster), &dir_bytes(d))?;
    }
    dev.write_blocks(g.reserved + g.fats * g.fat, &dir_bytes(0))?;
    for copy in 0..g.fats {
        dev.write_blocks(g.reserved + copy * g.fat, &fat)?;
    }
    dev.flush()?;
    dev.write_blocks(0, &bs)?;
    dev.flush()?;
    Ok(())
}

/// Whether `bs` (a boot sector) is a FAT16 volume's.
pub fn is_fat16(bs: &[u8]) -> bool {
    parse(bs).is_ok()
}

/// (geometry, serial, label) of a FAT16 boot sector.
fn parse(s: &[u8]) -> Result<(Geometry, u32, [u8; 11])> {
    if s.len() < 512 || s[510] != 0x55 || s[511] != 0xAA {
        return Err(Error::NotFat16);
    }
    let u16_at = |o: usize| u64::from(u16::from_le_bytes([s[o], s[o + 1]]));
    let bps = u16_at(11);
    let spc = u64::from(s[13]);
    let reserved = u16_at(14);
    let fats = u64::from(s[16]);
    let root_entries = u16_at(17);
    let total = match u16_at(19) {
        0 => u64::from(u32::from_le_bytes(s[32..36].try_into().unwrap())),
        t => t,
    };
    let fat = u16_at(22);
    if !bps.is_power_of_two()
        || !(512..=4096).contains(&bps)
        || spc == 0
        || !spc.is_power_of_two()
        || reserved == 0
        || !(1..=2).contains(&fats)
        || root_entries == 0
        || fat == 0
    {
        return Err(Error::NotFat16);
    }
    let root = (root_entries * ENTRY as u64).div_ceil(bps);
    let data = total
        .checked_sub(reserved + fats * fat + root)
        .ok_or(Error::NotFat16)?;
    let clusters = data / spc;
    if !(MIN_CLUSTERS_READ..=MAX_CLUSTERS).contains(&clusters) {
        return Err(Error::NotFat16);
    }
    if fat * bps / 2 < clusters + 2 {
        return Err(Error::Invalid("FAT smaller than the cluster count"));
    }
    let g = Geometry {
        bps,
        spc,
        reserved,
        fats,
        fat,
        root,
        clusters,
    };
    Ok((
        g,
        u32::from_le_bytes(s[39..43].try_into().unwrap()),
        s[43..54].try_into().unwrap(),
    ))
}

/// A FAT16 volume, read only.
#[derive(Debug)]
pub struct Fat16<D> {
    dev: D,
    g: Geometry,
    serial: u32,
    label: [u8; 11],
}

impl<D: BlockDevice> Fat16<D> {
    pub fn open(mut dev: D) -> Result<Self> {
        let mut bs = vec![0u8; dev.block_size().max(512) as usize];
        dev.read_blocks(0, &mut bs)?;
        let (g, serial, label) = parse(&bs)?;
        if dev.num_blocks() < g.data_start() + g.clusters * g.spc {
            return Err(Error::Invalid("volume larger than its device"));
        }
        Ok(Self {
            dev,
            g,
            serial,
            label,
        })
    }

    /// The volume serial number (boot sector).
    pub fn serial(&self) -> u32 {
        self.serial
    }

    /// The volume label (boot sector), without its padding.
    pub fn label(&self) -> String {
        let n = self
            .label
            .iter()
            .rposition(|&c| c != b' ')
            .map_or(0, |i| i + 1);
        self.label[..n].iter().map(|&b| char::from(b)).collect()
    }

    fn next_cluster(&mut self, c: u64) -> Result<Option<u64>> {
        let mut b = [0u8; 2];
        self.dev
            .read_at(self.g.reserved * self.g.bps + c * 2, &mut b)?;
        let v = u16::from_le_bytes(b);
        match v {
            v if v >= EOC_MIN => Ok(None),
            v if u64::from(v) >= 2 && u64::from(v) < self.g.clusters + 2 => Ok(Some(u64::from(v))),
            _ => Err(Error::Invalid("bad cluster chain")),
        }
    }

    /// The bytes of the chain starting at `first`, at most `limit` bytes.
    fn read_chain(&mut self, first: u64, limit: u64) -> Result<Vec<u8>> {
        let cs = self.g.cluster_bytes();
        let mut out = Vec::new();
        let mut c = Some(first);
        let mut steps = 0;
        while let Some(cur) = c {
            if out.len() as u64 >= limit {
                break;
            }
            if cur < 2 || cur >= self.g.clusters + 2 || steps > self.g.clusters {
                return Err(Error::Invalid("bad cluster chain"));
            }
            let mut buf = vec![0u8; cs as usize];
            self.dev.read_at(self.g.cluster_offset(cur), &mut buf)?;
            out.extend_from_slice(&buf);
            c = self.next_cluster(cur)?;
            steps += 1;
        }
        out.truncate(limit.min(out.len() as u64) as usize);
        Ok(out)
    }

    fn dir_nodes(&mut self, first_cluster: u64) -> Result<Vec<Node>> {
        let data = if first_cluster == 0 {
            let mut b = vec![0u8; (self.g.root * self.g.bps) as usize];
            self.dev
                .read_blocks(self.g.reserved + self.g.fats * self.g.fat, &mut b)?;
            b
        } else {
            // FAT limits directories to 65,536 entries.
            self.read_chain(first_cluster, 65_536 * ENTRY as u64)?
        };
        let offsets = (0..data.len() as u64 / ENTRY as u64).collect();
        Ok(Fat32::<D>::parse_dir(&DirScan { data, offsets }))
    }

    /// The entries of the directory at `path` (`/`-separated, from the
    /// root; without `.`, `..` and the volume label).
    pub fn read_dir(&mut self, path: &str) -> Result<Vec<Node>> {
        let mut cluster = 0u64;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let n = self
                .dir_nodes(cluster)?
                .into_iter()
                .find(|n| names_equal(&n.name, part))
                .ok_or(Error::NotFound)?;
            if !n.is_dir() {
                return Err(Error::NotADirectory);
            }
            cluster = u64::from(n.first_cluster);
            if cluster == 0 {
                return Err(Error::Invalid("directory without a cluster"));
            }
        }
        self.dir_nodes(cluster)
    }

    /// The contents of a file listed by [`Fat16::read_dir`].
    pub fn read_file(&mut self, node: &Node) -> Result<Vec<u8>> {
        if node.is_dir() {
            return Err(Error::IsADirectory);
        }
        if node.data_length == 0 {
            return Ok(Vec::new());
        }
        let v = self.read_chain(u64::from(node.first_cluster), node.data_length)?;
        if (v.len() as u64) < node.data_length {
            return Err(Error::Invalid("file shorter than its size"));
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mb_blockdev::RamDevice;

    const TS: u32 = (((2026 - 1980) << 9) | (1 << 5) | 1) << 16;

    fn opts() -> FormatOptions {
        FormatOptions {
            cluster_size: None,
            label: "MBEFI".into(),
            serial: 0x1234_5678,
            partition_offset: 2048,
            timestamp: TS,
        }
    }

    #[test]
    fn geometry_of_the_default_esp() {
        // 16 MiB: 2 KiB clusters with 512-byte sectors; with 4 KiB
        // sectors, exactly the fewest clusters FAT16 allows.
        let g = geometry(512, 32_768, None).unwrap();
        assert_eq!((g.spc, g.root, g.fat), (4, 32, 32));
        assert!(g.clusters >= MIN_CLUSTERS);
        let g = geometry(4096, 4096, None).unwrap();
        assert_eq!((g.spc, g.clusters), (1, MIN_CLUSTERS));
        assert_eq!(min_size(4096), 16 << 20);
        assert!(min_size(512) < 3 << 20);
        assert_eq!(geometry(4096, 4095, None), Err(Error::TooSmall));
        assert_eq!(
            geometry(512, min_size(512) / 512 - 1, None),
            Err(Error::TooSmall)
        );
        assert!(geometry(512, min_size(512) / 512, None).is_ok());
        // 2 GiB: 32 KiB clusters; more needs FAT32.
        assert_eq!(geometry(512, (4 << 20) - 2048, None).unwrap().spc, 64);
        assert!(geometry(512, 8 << 20, None).is_err());
    }

    #[test]
    fn writes_and_reads_back() {
        let big: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        let long = "A rather long file name.txt";
        let files: Vec<(&str, &[u8])> = vec![
            ("EFI/BOOT/BOOTX64.EFI", &big),
            ("EFI/BOOT/grubx64.efi", b"grub"),
            ("ENROLLME.CER", b""),
            (long, b"long"),
        ];
        for (bps, sectors) in [(512u32, 32_768u64), (4096, 4096)] {
            let mut dev = RamDevice::zeroed(bps, sectors);
            write_volume(&mut dev, &opts(), &files).unwrap();
            let mut fs = Fat16::open(&mut dev).unwrap();
            assert_eq!(fs.label(), "MBEFI");
            assert_eq!(fs.serial(), 0x1234_5678);
            let root: Vec<String> = fs
                .read_dir("/")
                .unwrap()
                .into_iter()
                .map(|n| n.name)
                .collect();
            assert_eq!(root, ["EFI", "ENROLLME.CER", long]);
            let boot = fs.read_dir("efi/boot").unwrap();
            assert_eq!(boot.len(), 2);
            assert_eq!(boot[1].name, "grubx64.efi");
            assert_eq!(fs.read_file(&boot[0]).unwrap(), big);
            assert_eq!(fs.read_file(&boot[1]).unwrap(), b"grub");
            assert_eq!(
                fs.read_dir("/EFI/BOOT/BOOTX64.EFI"),
                Err(Error::NotADirectory)
            );
            assert_eq!(fs.read_dir("/nope").err(), Some(Error::NotFound));
        }
    }

    #[test]
    fn deterministic() {
        let files: Vec<(&str, &[u8])> = vec![("EFI/BOOT/BOOTX64.EFI", &[7u8; 5000])];
        let make = || {
            let mut dev = RamDevice::zeroed(512, 32_768);
            write_volume(&mut dev, &opts(), &files).unwrap();
            let mut v = vec![0u8; 32_768 * 512];
            dev.read_at(0, &mut v).unwrap();
            v
        };
        assert!(make() == make());
    }

    #[test]
    fn too_many_files_write_nothing() {
        let mut dev = RamDevice::zeroed(512, 32_768);
        write_volume(&mut dev, &opts(), &[("OLD.EFI", b"old")]).unwrap();
        let mut before = vec![0u8; 32_768 * 512];
        dev.read_at(0, &mut before).unwrap();
        let huge = vec![1u8; 17 << 20];
        assert_eq!(
            write_volume(&mut dev, &opts(), &[("BIG.EFI", &huge)]),
            Err(Error::NoSpace)
        );
        assert_eq!(
            write_volume(&mut dev, &opts(), &[("a/b", b"1"), ("A/B", b"2")]),
            Err(Error::Exists)
        );
        assert_eq!(
            write_volume(&mut dev, &opts(), &[("a", b"1"), ("a/b", b"2")]),
            Err(Error::NotADirectory)
        );
        let mut after = vec![0u8; 32_768 * 512];
        dev.read_at(0, &mut after).unwrap();
        assert!(before == after);
        // A full root directory.
        let names: Vec<String> = (0..600).map(|i| alloc::format!("F{i}")).collect();
        let many: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
        assert_eq!(write_volume(&mut dev, &opts(), &many), Err(Error::NoSpace));
    }

    #[test]
    fn not_fat16() {
        let mut dev = RamDevice::zeroed(512, 140_000);
        crate::format(&mut dev, &opts()).unwrap();
        assert!(Fat16::open(&mut dev).is_err());
        let mut bs = vec![0u8; 512];
        dev.read_at(0, &mut bs).unwrap();
        assert!(!is_fat16(&bs));
        assert!(!is_fat16(&[0u8; 512]));
    }
}
