use alloc::vec::Vec;

use crate::{BlockDevice, Error, ReadAt, Result, check_request};

/// A run of file bytes stored contiguously on a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// Offset within the file, in bytes.
    pub file_offset: u64,
    /// Offset on the backing device, in bytes.
    pub disk_offset: u64,
    /// Length in bytes.
    pub len: u64,
}

/// Merges adjacent extents that are also adjacent on disk.
pub fn coalesce(extents: &mut Vec<Extent>) {
    extents.sort_by_key(|e| e.file_offset);
    let mut out: Vec<Extent> = Vec::with_capacity(extents.len());
    for e in extents.drain(..) {
        if e.len == 0 {
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.file_offset.checked_add(last.len) == Some(e.file_offset)
            && last.disk_offset.checked_add(last.len) == Some(e.disk_offset)
        {
            // Past u64 the bounds checks of the callers refuse it.
            last.len = last.len.saturating_add(e.len);
            continue;
        }
        out.push(e);
    }
    *extents = out;
}

/// A read-only virtual device whose content is a file described by extents
/// on `inner`, presented with its own block size (e.g. 2048 for a CD).
/// Bytes past the end of the file, or in holes, read as zero.
#[derive(Debug)]
pub struct ExtentMap<D> {
    inner: D,
    extents: Vec<Extent>,
    file_len: u64,
    block_size: u32,
}

impl<D: BlockDevice> ExtentMap<D> {
    pub fn new(inner: D, mut extents: Vec<Extent>, file_len: u64, block_size: u32) -> Result<Self> {
        if !block_size.is_power_of_two() || block_size < 512 {
            return Err(Error::Other("invalid block size"));
        }
        coalesce(&mut extents);
        if file_len
            .div_ceil(u64::from(block_size))
            .checked_mul(u64::from(block_size))
            .is_none()
        {
            return Err(Error::OutOfRange);
        }
        let mut prev_end = 0u64;
        for e in &extents {
            if e.file_offset < prev_end {
                return Err(Error::Other("overlapping extents"));
            }
            let end = e.disk_offset.checked_add(e.len).ok_or(Error::OutOfRange)?;
            let file_end = e.file_offset.checked_add(e.len).ok_or(Error::OutOfRange)?;
            if end > inner.size() || file_end > file_len {
                return Err(Error::OutOfRange);
            }
            prev_end = file_end;
        }
        Ok(Self {
            inner,
            extents,
            file_len,
            block_size,
        })
    }
    pub fn extents(&self) -> &[Extent] {
        &self.extents
    }
    pub fn file_len(&self) -> u64 {
        self.file_len
    }
    /// The single disk extent if the whole file is contiguous.
    pub fn contiguous(&self) -> Option<Extent> {
        match self.extents.as_slice() {
            [e] if e.file_offset == 0 && e.len == self.file_len => Some(*e),
            _ => None,
        }
    }
    pub fn inner(&mut self) -> &mut D {
        &mut self.inner
    }
}

impl<D: BlockDevice> BlockDevice for ExtentMap<D> {
    fn block_size(&self) -> u32 {
        self.block_size
    }
    fn num_blocks(&self) -> u64 {
        self.file_len.div_ceil(u64::from(self.block_size))
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        check_request(self, lba, buf.len())?;
        let start = lba * u64::from(self.block_size);
        let end = start + buf.len() as u64;
        // First extent that ends after `start`.
        let mut i = self
            .extents
            .partition_point(|e| e.file_offset + e.len <= start);
        let mut pos = start;
        while pos < end {
            let next = self.extents.get(i).copied();
            match next {
                Some(e) if e.file_offset <= pos => {
                    let n = core::cmp::min(end, e.file_offset + e.len) - pos;
                    let at = (pos - start) as usize;
                    self.inner.read_at(
                        e.disk_offset + (pos - e.file_offset),
                        &mut buf[at..at + n as usize],
                    )?;
                    pos += n;
                    i += 1;
                }
                _ => {
                    // Hole or tail: zero until the next extent or the end.
                    let stop = next.map_or(end, |e| core::cmp::min(end, e.file_offset));
                    let at = (pos - start) as usize;
                    buf[at..at + (stop - pos) as usize].fill(0);
                    pos = stop;
                }
            }
        }
        Ok(())
    }
    fn write_blocks(&mut self, _lba: u64, _buf: &[u8]) -> Result<()> {
        Err(Error::ReadOnly)
    }
    fn read_only(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RamDevice;
    use alloc::vec;
    use proptest::prelude::*;

    fn disk() -> RamDevice {
        let mut d = RamDevice::zeroed(512, 256);
        let mut buf = vec![0u8; 512 * 256];
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i * 7 % 251) as u8;
        }
        d.write_blocks(0, &buf).unwrap();
        d
    }

    proptest! {
        #[test]
        fn matches_reference(
            parts in prop::collection::vec((0u64..200, 1u64..9), 1..6),
            vbs in prop::sample::select(vec![512u32, 2048, 4096]),
            tail in 0u64..2048,
        ) {
            let mut d = disk();
            let src = d.data().to_vec();
            // Build a file from disk chunks (in 512-byte sectors) + a partial tail.
            let mut extents = vec![];
            let mut reference = vec![];
            let mut fo = 0;
            for (sector, count) in &parts {
                let len = count * 512;
                let off = sector * 512;
                extents.push(Extent { file_offset: fo, disk_offset: off, len });
                reference.extend_from_slice(&src[off as usize..(off + len) as usize]);
                fo += len;
            }
            let tail = tail.min(512);
            if tail > 0 {
                extents.push(Extent { file_offset: fo, disk_offset: 0, len: tail });
                reference.extend_from_slice(&src[..tail as usize]);
                fo += tail;
            }
            let mut m = ExtentMap::new(&mut d, extents, fo, vbs).unwrap();
            let mut out = vec![0u8; (m.num_blocks() * u64::from(vbs)) as usize];
            m.read_blocks(0, &mut out).unwrap();
            prop_assert_eq!(&out[..reference.len()], &reference[..]);
            prop_assert!(out[reference.len()..].iter().all(|&b| b == 0));
            // Per-block reads agree with the full read.
            for lba in 0..m.num_blocks() {
                let mut b = vec![0u8; vbs as usize];
                m.read_blocks(lba, &mut b).unwrap();
                let o = (lba * u64::from(vbs)) as usize;
                prop_assert_eq!(&b[..], &out[o..o + vbs as usize]);
            }
        }
    }

    #[test]
    fn read_at_unaligned() {
        let mut d = disk();
        let src = d.data().to_vec();
        let mut buf = vec![0u8; 1500];
        d.read_at(300, &mut buf).unwrap();
        assert_eq!(&buf[..], &src[300..1800]);
        d.write_at(510, &[1, 2, 3, 4]).unwrap();
        let mut b = [0u8; 4];
        d.read_at(510, &mut b).unwrap();
        assert_eq!(b, [1, 2, 3, 4]);
    }

    #[test]
    fn rejects_overlapping_extents_and_overflow() {
        let mut d = disk();
        let overlapping = vec![
            Extent {
                file_offset: 0,
                disk_offset: 0,
                len: 1024,
            },
            Extent {
                file_offset: 512,
                disk_offset: 1024,
                len: 512,
            },
        ];
        assert!(ExtentMap::new(&mut d, overlapping, 1024, 512).is_err());
        assert!(ExtentMap::new(&mut d, vec![], u64::MAX, 512).is_err());
    }
}
