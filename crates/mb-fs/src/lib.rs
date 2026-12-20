//! The data partition's file system, exFAT (the default) or FAT32, behind
//! one API: what the boot menus, the image scanner and the host tool use.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use mb_blockdev::{BlockDevice, Extent, ReadAt};
use mb_exfat::ExFat;
use mb_fat::Fat32;

/// Which file system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    ExFat,
    Fat32,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::ExFat => "exFAT",
            Kind::Fat32 => "FAT32",
        }
    }
    /// Largest file the file system can hold.
    pub fn max_file_size(self) -> u64 {
        match self {
            Kind::ExFat => u64::MAX,
            Kind::Fat32 => mb_fat::MAX_FILE_SIZE,
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Io(mb_blockdev::Error),
    /// Neither exFAT nor FAT32.
    Unknown,
    Invalid(&'static str),
    NotFound,
    NotADirectory,
    IsADirectory,
    Exists,
    NoSpace,
    InvalidName,
    TooLarge,
}

impl From<mb_blockdev::Error> for Error {
    fn from(e: mb_blockdev::Error) -> Self {
        Error::Io(e)
    }
}

impl From<mb_exfat::Error> for Error {
    fn from(e: mb_exfat::Error) -> Self {
        use mb_exfat::Error as E;
        match e {
            E::Io(e) => Error::Io(e),
            E::NotExfat => Error::Unknown,
            E::Invalid(s) => Error::Invalid(s),
            E::NotFound => Error::NotFound,
            E::NotADirectory => Error::NotADirectory,
            E::IsADirectory => Error::IsADirectory,
            E::Exists => Error::Exists,
            E::NoSpace => Error::NoSpace,
            E::InvalidName => Error::InvalidName,
        }
    }
}

impl From<mb_fat::Error> for Error {
    fn from(e: mb_fat::Error) -> Self {
        use mb_fat::Error as E;
        match e {
            E::Io(e) => Error::Io(e),
            E::NotFat32 | E::NotFat16 => Error::Unknown,
            E::Invalid(s) => Error::Invalid(s),
            E::NotFound => Error::NotFound,
            E::NotADirectory => Error::NotADirectory,
            E::IsADirectory => Error::IsADirectory,
            E::Exists => Error::Exists,
            E::NoSpace => Error::NoSpace,
            E::InvalidName => Error::InvalidName,
            E::TooLarge => Error::TooLarge,
            E::TooSmall => Error::Invalid("volume too small for FAT32"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Unknown => f.write_str("neither an exFAT nor a FAT32 volume"),
            Error::Invalid(s) => write!(f, "corrupt volume: {s}"),
            Error::NotFound => f.write_str("no such file or directory"),
            Error::NotADirectory => f.write_str("not a directory"),
            Error::IsADirectory => f.write_str("is a directory"),
            Error::Exists => f.write_str("file exists"),
            Error::NoSpace => f.write_str("not enough contiguous free space"),
            Error::InvalidName => f.write_str("invalid file name"),
            Error::TooLarge => f.write_str("FAT32 cannot hold files of 4 GiB or more"),
        }
    }
}

impl core::error::Error for Error {}

pub type Result<T, E = Error> = core::result::Result<T, E>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Inner {
    ExFat(mb_exfat::Node),
    Fat(mb_fat::Node),
}

/// A file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub data_length: u64,
    /// Bytes written so far (exFAT; the whole size on FAT32).
    pub valid_data_length: u64,
    /// DOS date << 16 | DOS time.
    pub timestamp: u32,
    inner: Inner,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        match &self.inner {
            Inner::ExFat(n) => n.is_dir(),
            Inner::Fat(n) => n.is_dir(),
        }
    }
    pub fn is_root(&self) -> bool {
        match &self.inner {
            Inner::ExFat(n) => n.is_root(),
            Inner::Fat(n) => n.is_root(),
        }
    }
    /// The first cluster of its data (0 if none): identifies a directory.
    pub fn first_cluster(&self) -> u32 {
        match &self.inner {
            Inner::ExFat(n) => n.first_cluster,
            Inner::Fat(n) => n.first_cluster,
        }
    }
}

impl From<mb_exfat::Node> for Node {
    fn from(n: mb_exfat::Node) -> Self {
        Node {
            name: n.name.clone(),
            data_length: n.data_length,
            valid_data_length: n.valid_data_length,
            timestamp: n.timestamp,
            inner: Inner::ExFat(n),
        }
    }
}

impl From<mb_fat::Node> for Node {
    fn from(n: mb_fat::Node) -> Self {
        Node {
            name: n.name.clone(),
            data_length: n.data_length,
            valid_data_length: n.data_length,
            timestamp: n.timestamp,
            inner: Inner::Fat(n),
        }
    }
}

/// Suffix of the temporary file [`DataFs::replace_file`] writes first.
pub const TMP_SUFFIX: &str = ".mbtmp";

/// A mounted data partition.
#[derive(Debug)]
pub enum DataFs<D> {
    ExFat(ExFat<D>),
    Fat32(Fat32<D>),
}

/// Dispatches to the file system, converting nodes and errors.
macro_rules! both {
    ($self:ident, $fs:ident => $e:expr) => {
        match $self {
            DataFs::ExFat($fs) => $e,
            DataFs::Fat32($fs) => $e,
        }
    };
}

/// The file system's own node for `n`.
macro_rules! node {
    (ExFat, $n:expr) => {
        match &$n.inner {
            Inner::ExFat(x) => x,
            Inner::Fat(_) => return Err(Error::Invalid("node of another file system")),
        }
    };
    (Fat, $n:expr) => {
        match &$n.inner {
            Inner::Fat(x) => x,
            Inner::ExFat(_) => return Err(Error::Invalid("node of another file system")),
        }
    };
}

/// Which file system the volume on `dev` has (from its boot sector).
pub fn probe<D: BlockDevice>(dev: &mut D) -> Result<Kind> {
    let mut b = [0u8; 512];
    dev.read_at(0, &mut b)?;
    if mb_exfat::boot::BootSector::parse(&b).is_ok() {
        Ok(Kind::ExFat)
    } else if mb_fat::Bpb::parse(&b).is_ok() {
        Ok(Kind::Fat32)
    } else {
        Err(Error::Unknown)
    }
}

impl<D: BlockDevice> DataFs<D> {
    /// Mounts an exFAT or FAT32 volume.
    pub fn open(mut dev: D) -> Result<Self> {
        Ok(match probe(&mut dev)? {
            Kind::ExFat => DataFs::ExFat(ExFat::open(dev)?),
            Kind::Fat32 => DataFs::Fat32(Fat32::open(dev)?),
        })
    }

    pub fn kind(&self) -> Kind {
        match self {
            DataFs::ExFat(_) => Kind::ExFat,
            DataFs::Fat32(_) => Kind::Fat32,
        }
    }
    pub fn label(&self) -> &str {
        both!(self, fs => fs.label())
    }
    pub fn cluster_size(&self) -> u64 {
        both!(self, fs => fs.cluster_size())
    }
    pub fn device(&mut self) -> &mut D {
        both!(self, fs => fs.device())
    }
    pub fn into_device(self) -> D {
        both!(self, fs => fs.into_device())
    }
    /// Timestamp stamped on new entries (DOS date << 16 | DOS time).
    pub fn set_timestamp(&mut self, t: u32) {
        both!(self, fs => fs.timestamp = t)
    }
    pub fn root(&self) -> Node {
        both!(self, fs => fs.root().into())
    }
    pub fn names_equal(&self, a: &str, b: &str) -> bool {
        both!(self, fs => fs.names_equal(a, b))
    }

    pub fn read_dir(&mut self, dir: &Node) -> Result<Vec<Node>> {
        Ok(match self {
            DataFs::ExFat(fs) => fs
                .read_dir(node!(ExFat, dir))?
                .into_iter()
                .map(Node::from)
                .collect(),
            DataFs::Fat32(fs) => fs
                .read_dir(node!(Fat, dir))?
                .into_iter()
                .map(Node::from)
                .collect(),
        })
    }
    pub fn find(&mut self, dir: &Node, name: &str) -> Result<Node> {
        Ok(match self {
            DataFs::ExFat(fs) => fs.find(node!(ExFat, dir), name)?.into(),
            DataFs::Fat32(fs) => fs.find(node!(Fat, dir), name)?.into(),
        })
    }
    pub fn lookup(&mut self, path: &str) -> Result<Node> {
        Ok(both!(self, fs => fs.lookup(path)?.into()))
    }
    pub fn read(&mut self, node: &Node, offset: u64, buf: &mut [u8]) -> Result<usize> {
        Ok(match self {
            DataFs::ExFat(fs) => fs.read(node!(ExFat, node), offset, buf)?,
            DataFs::Fat32(fs) => fs.read(node!(Fat, node), offset, buf)?,
        })
    }
    pub fn read_to_vec(&mut self, node: &Node) -> Result<Vec<u8>> {
        Ok(match self {
            DataFs::ExFat(fs) => fs.read_to_vec(node!(ExFat, node))?,
            DataFs::Fat32(fs) => fs.read_to_vec(node!(Fat, node))?,
        })
    }
    /// Byte extents (relative to the volume) of the node's data.
    pub fn extents(&mut self, node: &Node) -> Result<Vec<Extent>> {
        Ok(match self {
            DataFs::ExFat(fs) => fs.extents(node!(ExFat, node))?,
            DataFs::Fat32(fs) => fs.extents(node!(Fat, node))?,
        })
    }
    pub fn free_clusters(&mut self) -> Result<u32> {
        Ok(both!(self, fs => fs.free_clusters()?))
    }
    /// The smallest size, in bytes, the file system can be shrunk to.
    pub fn min_size(&mut self) -> Result<u64> {
        Ok(match self {
            DataFs::ExFat(fs) => fs.min_size()?,
            DataFs::Fat32(fs) => fs.min_size()?,
        })
    }
    /// Shrinks the file system to at most `max_bytes` (see the per-FS
    /// docs); returns its new size.
    pub fn shrink(&mut self, max_bytes: u64) -> Result<u64> {
        Ok(match self {
            DataFs::ExFat(fs) => fs.shrink(max_bytes)?,
            DataFs::Fat32(fs) => fs.shrink(max_bytes)?,
        })
    }
    pub fn largest_free_run(&mut self) -> Result<u32> {
        Ok(both!(self, fs => fs.largest_free_run()?))
    }

    /// Whether the volume was not cleanly unmounted before this mount
    /// (left so for a checker: `sync` does not mark it clean).
    pub fn was_dirty(&self) -> bool {
        both!(self, fs => fs.was_dirty())
    }

    /// The largest run of free clusters there would be once `node` is
    /// removed: [`DataFs::largest_free_run`], or the node's own clusters
    /// merged with the free clusters around them.
    pub fn largest_free_run_without(&mut self, node: &Node) -> Result<u32> {
        let mut best = self.largest_free_run()?;
        if node.is_root() {
            return Ok(best);
        }
        let mut runs: Vec<(u32, u32)> = match self {
            DataFs::ExFat(fs) => fs
                .runs(node!(ExFat, node))?
                .iter()
                .map(|r| (r.first, r.count))
                .collect(),
            DataFs::Fat32(fs) => fs
                .runs(node!(Fat, node))?
                .iter()
                .map(|r| (r.first, r.count))
                .collect(),
        };
        runs.sort_unstable();
        let end = both!(self, fs => fs.cluster_count()) + 2; // one past the last cluster
        let freed = |c: u32| {
            let i = runs.partition_point(|&(f, _)| f <= c);
            i > 0 && c - runs[i - 1].0 < runs[i - 1].1
        };
        let mut covered = 0u32; // clusters below this are in a run already measured
        for &(first, count) in &runs {
            if first < covered {
                continue;
            }
            let mut a = first;
            while a > 2 && (freed(a - 1) || both!(self, fs => fs.cluster_is_free(a - 1)?)) {
                a -= 1;
            }
            let mut b = first.saturating_add(count).min(end);
            while b < end && (freed(b) || both!(self, fs => fs.cluster_is_free(b)?)) {
                b += 1;
            }
            best = best.max(b - a);
            covered = b;
        }
        Ok(best)
    }

    /// Checks that a file of `size` bytes fits in one contiguous run, once
    /// `old` (the file it replaces) is removed. Fails with
    /// [`Error::NoSpace`] or [`Error::TooLarge`], changing nothing.
    pub fn ensure_room(&mut self, old: Option<&Node>, size: u64) -> Result<()> {
        if size > self.kind().max_file_size() {
            return Err(Error::TooLarge);
        }
        let need = size.div_ceil(self.cluster_size());
        let have = match old {
            Some(n) => self.largest_free_run_without(n)?,
            None => self.largest_free_run()?,
        };
        if need > u64::from(have) {
            return Err(Error::NoSpace);
        }
        Ok(())
    }

    /// Writes `data` as `dir/name`, replacing the file there if any. The
    /// space is checked before the old file is touched, so a replacement
    /// that cannot fit leaves the old file in place. When both fit at once,
    /// the new content is written as a temporary file `name.mbtmp` first,
    /// then switched in with one entry write: a power cut leaves the old
    /// or the new content, never none.
    pub fn replace_file(&mut self, dir: &mut Node, name: &str, data: &[u8]) -> Result<Node> {
        let old = match self.find(dir, name) {
            Ok(n) if n.is_dir() => return Err(Error::IsADirectory),
            Ok(n) => Some(n),
            Err(Error::NotFound) => None,
            Err(e) => return Err(e),
        };
        let Some(mut old) = old else {
            return self.write_file(dir, name, data);
        };
        let tmp = alloc::format!("{name}{TMP_SUFFIX}");
        // A temporary file left by an interrupted replacement.
        match self.find(dir, &tmp) {
            Ok(n) if !n.is_dir() => self.remove(&n)?,
            Ok(_) => return Err(Error::Exists),
            Err(Error::NotFound) => {}
            Err(e) => return Err(e),
        }
        if self.ensure_room(None, data.len() as u64).is_err() {
            // Not room for both: the old file goes first.
            self.ensure_room(Some(&old), data.len() as u64)?;
            self.remove(&old)?;
            return self.write_file(dir, name, data);
        }
        let new = self.write_file(dir, &tmp, data)?;
        // The new content on the device before the entry points to it.
        self.flush()?;
        match (&mut old.inner, &new.inner) {
            (Inner::ExFat(o), Inner::ExFat(n)) => match self {
                DataFs::ExFat(fs) => fs.replace_contents(o, n)?,
                DataFs::Fat32(_) => return Err(Error::Invalid("node of another file system")),
            },
            (Inner::Fat(o), Inner::Fat(n)) => match self {
                DataFs::Fat32(fs) => fs.replace_contents(o, n)?,
                DataFs::ExFat(_) => return Err(Error::Invalid("node of another file system")),
            },
            _ => return Err(Error::Invalid("node of another file system")),
        }
        Ok(match old.inner {
            Inner::ExFat(n) => n.into(),
            Inner::Fat(n) => n.into(),
        })
    }

    pub fn mkdir(&mut self, parent: &mut Node, name: &str) -> Result<Node> {
        let n: Node = match self {
            DataFs::ExFat(fs) => {
                let mut p = node!(ExFat, parent).clone();
                let n = fs.mkdir(&mut p, name)?;
                *parent = p.into();
                n.into()
            }
            DataFs::Fat32(fs) => {
                let mut p = node!(Fat, parent).clone();
                let n = fs.mkdir(&mut p, name)?;
                *parent = p.into();
                n.into()
            }
        };
        Ok(n)
    }
    pub fn mkdir_all(&mut self, path: &str) -> Result<Node> {
        Ok(both!(self, fs => fs.mkdir_all(path)?.into()))
    }
    /// Creates a file of `size` bytes in one contiguous run of clusters.
    pub fn create_contiguous(&mut self, dir: &mut Node, name: &str, size: u64) -> Result<Node> {
        self.create_contiguous_aligned(dir, name, size, 0, 1)
    }
    /// [`DataFs::create_contiguous`], with the file's first byte at a volume
    /// offset that, plus `phase` (the partition's disk offset), is a multiple
    /// of `align` (a power of two).
    pub fn create_contiguous_aligned(
        &mut self,
        dir: &mut Node,
        name: &str,
        size: u64,
        phase: u64,
        align: u64,
    ) -> Result<Node> {
        if size > self.kind().max_file_size() {
            return Err(Error::TooLarge);
        }
        let n: Node = match self {
            DataFs::ExFat(fs) => {
                let mut d = node!(ExFat, dir).clone();
                let n = fs.create_contiguous_aligned(&mut d, name, size, phase, align)?;
                *dir = d.into();
                n.into()
            }
            DataFs::Fat32(fs) => {
                let mut d = node!(Fat, dir).clone();
                let n = fs.create_contiguous_aligned(&mut d, name, size, phase, align)?;
                *dir = d.into();
                n.into()
            }
        };
        Ok(n)
    }
    pub fn write(&mut self, node: &Node, offset: u64, data: &[u8]) -> Result<()> {
        match self {
            DataFs::ExFat(fs) => fs.write(node!(ExFat, node), offset, data)?,
            DataFs::Fat32(fs) => fs.write(node!(Fat, node), offset, data)?,
        }
        Ok(())
    }
    /// Marks the first `len` bytes written (exFAT; nothing to do on FAT32).
    pub fn set_valid_length(&mut self, node: &mut Node, len: u64) -> Result<()> {
        if let DataFs::ExFat(fs) = self {
            let mut n = node!(ExFat, node).clone();
            fs.set_valid_length(&mut n, len)?;
            *node = n.into();
        }
        Ok(())
    }
    pub fn write_file(&mut self, dir: &mut Node, name: &str, data: &[u8]) -> Result<Node> {
        let mut n = self.create_contiguous(dir, name, data.len() as u64)?;
        self.write(&n, 0, data)?;
        self.set_valid_length(&mut n, data.len() as u64)?;
        Ok(n)
    }
    pub fn remove(&mut self, node: &Node) -> Result<()> {
        match self {
            DataFs::ExFat(fs) => fs.remove(node!(ExFat, node))?,
            DataFs::Fat32(fs) => fs.remove(node!(Fat, node))?,
        }
        Ok(())
    }
    pub fn sync(&mut self) -> Result<()> {
        both!(self, fs => fs.sync()?);
        Ok(())
    }
    /// Flushes the device (what was written reaches it before what follows).
    pub fn flush(&mut self) -> Result<()> {
        both!(self, fs => fs.device().flush().map_err(mb_exfat::Error::from)?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mb_blockdev::RamDevice;

    fn both() -> [DataFs<RamDevice>; 2] {
        let mut a = RamDevice::zeroed(512, 64 * 2048);
        mb_exfat::format(&mut a, &mb_exfat::FormatOptions::default()).unwrap();
        let mut b = RamDevice::zeroed(512, 64 * 2048);
        mb_fat::format(
            &mut b,
            &mb_fat::FormatOptions {
                cluster_size: Some(512),
                label: "MBDATA".into(),
                ..Default::default()
            },
        )
        .unwrap();
        [DataFs::open(a).unwrap(), DataFs::open(b).unwrap()]
    }

    #[test]
    fn same_behaviour() {
        for (fs, kind) in both().iter_mut().zip([Kind::ExFat, Kind::Fat32]) {
            assert_eq!(fs.kind(), kind);
            let mut d = fs.mkdir_all("/multiboot/x").unwrap();
            fs.write_file(&mut d, "Some File.txt", b"hello").unwrap();
            let n = fs.lookup("/MULTIBOOT/x/some file.TXT").unwrap();
            assert_eq!(n.name, "Some File.txt");
            assert_eq!(n.valid_data_length, 5);
            assert_eq!(fs.read_to_vec(&n).unwrap(), b"hello");
            assert_eq!(fs.extents(&n).unwrap().len(), 1);
            assert_eq!(fs.lookup("/nope").err(), Some(Error::NotFound));
            fs.remove(&n).unwrap();
            assert!(fs.read_dir(&d).unwrap().is_empty());
            fs.sync().unwrap();
        }
        assert_eq!(
            DataFs::open(RamDevice::zeroed(512, 2048)).err(),
            Some(Error::Unknown)
        );
    }

    #[test]
    fn replace_checks_room_first() {
        use alloc::vec;
        for fs in both().iter_mut() {
            let cs = fs.cluster_size() as usize;
            let mut root = fs.root();
            // a | old | b | fill: then free a, so the free space is a's
            // four clusters, and old's ten next to them once it is removed.
            fs.write_file(&mut root, "a", &vec![1; 4 * cs]).unwrap();
            let old = fs.write_file(&mut root, "old", &vec![2; 10 * cs]).unwrap();
            fs.write_file(&mut root, "b", &vec![3; cs]).unwrap();
            let rest = fs.largest_free_run().unwrap() as u64 * cs as u64;
            fs.create_contiguous(&mut root, "fill", rest).unwrap();
            let a = fs.lookup("/a").unwrap();
            fs.remove(&a).unwrap();
            assert_eq!(fs.largest_free_run().unwrap(), 4);
            assert_eq!(fs.largest_free_run_without(&old).unwrap(), 14);
            // Too large: refused, the old file intact.
            let big = vec![9; 14 * cs + 1];
            assert_eq!(
                fs.replace_file(&mut root, "old", &big).err(),
                Some(Error::NoSpace)
            );
            let n = fs.lookup("/old").unwrap();
            assert_eq!(fs.read_to_vec(&n).unwrap(), vec![2; 10 * cs]);
            // Fits only in the old file's place and the free space before it.
            let data = vec![7; 14 * cs];
            fs.replace_file(&mut root, "old", &data).unwrap();
            let n = fs.lookup("/old").unwrap();
            assert_eq!(fs.read_to_vec(&n).unwrap(), data);
            assert_eq!(fs.largest_free_run().unwrap(), 0);
            fs.sync().unwrap();
        }
    }

    /// With room for both, the new content goes to a temporary file then
    /// replaces the old one's: same entry, no temporary file left, the old
    /// clusters free again; a temporary file left by a cut is replaced.
    #[test]
    fn replace_switches_contents() {
        for mut fs in both() {
            let mut root = fs.root();
            fs.write_file(&mut root, "keep", b"kept").unwrap();
            fs.write_file(&mut root, "cfg.json", &[1; 3000]).unwrap();
            let free = fs.free_clusters().unwrap();
            fs.write_file(&mut root, "cfg.json.mbtmp", b"stale")
                .unwrap();
            let n = fs
                .replace_file(&mut root, "cfg.json", b"{\"timeout\":3}")
                .unwrap();
            assert_eq!(n.data_length, 13);
            let names: alloc::vec::Vec<String> = fs
                .read_dir(&root)
                .unwrap()
                .into_iter()
                .map(|n| n.name)
                .collect();
            assert_eq!(names, ["keep", "cfg.json"], "{}", fs.kind());
            let n = fs.lookup("/cfg.json").unwrap();
            assert_eq!(fs.read_to_vec(&n).unwrap(), b"{\"timeout\":3}");
            let k = fs.lookup("/keep").unwrap();
            assert_eq!(fs.read_to_vec(&k).unwrap(), b"kept");
            fs.sync().unwrap();
            // 3000 bytes then 13: as many clusters or fewer in use.
            assert!(fs.free_clusters().unwrap() >= free, "{}", fs.kind());
            fs.replace_file(&mut root, "cfg.json", &[5; 5000]).unwrap();
            let n = fs.lookup("/cfg.json").unwrap();
            assert_eq!(fs.read_to_vec(&n).unwrap(), [5u8; 5000]);
            fs.sync().unwrap();
        }
    }

    #[test]
    fn probe_rejects_ntfs() {
        let mut dev = RamDevice::zeroed(512, 2048);
        let mut s0 = [0u8; 512];
        s0[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
        s0[3..11].copy_from_slice(b"NTFS    ");
        s0[11..13].copy_from_slice(&512u16.to_le_bytes());
        s0[13] = 8;
        s0[510] = 0x55;
        s0[511] = 0xAA;
        dev.write_at(0, &s0).unwrap();
        assert_eq!(probe(&mut dev), Err(Error::Unknown));
    }
}
