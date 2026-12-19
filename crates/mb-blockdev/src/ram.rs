use alloc::vec::Vec;

use crate::{BlockDevice, Error, Result, check_request};

/// A device backed by a byte buffer.
#[derive(Debug, Clone)]
pub struct RamDevice<B = Vec<u8>> {
    data: B,
    block_size: u32,
    read_only: bool,
}

impl RamDevice<Vec<u8>> {
    pub fn zeroed(block_size: u32, blocks: u64) -> Self {
        Self::new(
            alloc::vec![0; (blocks * u64::from(block_size)) as usize],
            block_size,
        )
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> RamDevice<B> {
    /// The buffer length is truncated down to a whole number of blocks.
    pub fn new(data: B, block_size: u32) -> Self {
        assert!(block_size.is_power_of_two() && block_size >= 512);
        Self {
            data,
            block_size,
            read_only: false,
        }
    }
    pub fn set_read_only(&mut self, ro: bool) {
        self.read_only = ro;
    }
    pub fn data(&self) -> &[u8] {
        self.data.as_ref()
    }
    pub fn into_inner(self) -> B {
        self.data
    }
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> BlockDevice for RamDevice<B> {
    fn block_size(&self) -> u32 {
        self.block_size
    }
    fn num_blocks(&self) -> u64 {
        self.data.as_ref().len() as u64 / u64::from(self.block_size)
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        check_request(self, lba, buf.len())?;
        let off = (lba * u64::from(self.block_size)) as usize;
        buf.copy_from_slice(&self.data.as_ref()[off..off + buf.len()]);
        Ok(())
    }
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<()> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        check_request(self, lba, buf.len())?;
        let off = (lba * u64::from(self.block_size)) as usize;
        self.data.as_mut()[off..off + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
}
