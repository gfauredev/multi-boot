use crate::{BlockDevice, Result, check_request};

/// A contiguous range of blocks of a parent device (e.g. a partition).
#[derive(Debug)]
pub struct Slice<D> {
    inner: D,
    first: u64,
    count: u64,
}

impl<D: BlockDevice> Slice<D> {
    /// `first` and `count` are in blocks of the parent device.
    pub fn new(inner: D, first: u64, count: u64) -> Result<Self> {
        if first
            .checked_add(count)
            .is_none_or(|e| e > inner.num_blocks())
        {
            return Err(crate::Error::OutOfRange);
        }
        Ok(Self {
            inner,
            first,
            count,
        })
    }
    pub fn first_block(&self) -> u64 {
        self.first
    }
    pub fn inner(&mut self) -> &mut D {
        &mut self.inner
    }
    pub fn into_inner(self) -> D {
        self.inner
    }
}

impl<D: BlockDevice> BlockDevice for Slice<D> {
    fn block_size(&self) -> u32 {
        self.inner.block_size()
    }
    fn num_blocks(&self) -> u64 {
        self.count
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        check_request(self, lba, buf.len())?;
        self.inner.read_blocks(self.first + lba, buf)
    }
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<()> {
        check_request(self, lba, buf.len())?;
        self.inner.write_blocks(self.first + lba, buf)
    }
    fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }
}
