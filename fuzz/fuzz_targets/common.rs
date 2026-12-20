// Shared by the targets (included with `include!`).

/// The input as a device of `bs`-byte blocks (zero-padded).
#[allow(dead_code)]
fn device(data: &[u8], bs: u32) -> mb_blockdev::RamDevice {
    let mut v = data.to_vec();
    let bs = bs as usize;
    v.resize(v.len().div_ceil(bs).max(1) * bs, 0);
    mb_blockdev::RamDevice::new(v, bs as u32)
}

/// The input as the start of a 64 MiB disk (zeros after it, writes there
/// dropped): a short input stands for a whole file system.
#[allow(dead_code)]
struct Disk<'a> {
    data: &'a [u8],
    bs: u32,
}

impl mb_blockdev::BlockDevice for Disk<'_> {
    fn block_size(&self) -> u32 {
        self.bs
    }
    fn num_blocks(&self) -> u64 {
        (64 << 20) / u64::from(self.bs)
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> mb_blockdev::Result<()> {
        mb_blockdev::check_request(self, lba, buf.len())?;
        let at = lba * u64::from(self.bs);
        buf.fill(0);
        if at < self.data.len() as u64 {
            let at = at as usize;
            let n = buf.len().min(self.data.len() - at);
            buf[..n].copy_from_slice(&self.data[at..at + n]);
        }
        Ok(())
    }
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> mb_blockdev::Result<()> {
        mb_blockdev::check_request(self, lba, buf.len())
    }
}
