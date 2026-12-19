//! The physical boot disk, through the firmware's `EFI_BLOCK_IO_PROTOCOL`.
use alloc::vec;
use alloc::vec::Vec;

use mb_blockdev::{BlockDevice, Error, Result, check_request};
use uefi::Handle;
use uefi::boot::{self, OpenProtocolAttributes, OpenProtocolParams};
use uefi::proto::media::block::BlockIO;
use uefi_raw::protocol::block::BlockIoProtocol;

/// A cheap, clonable handle on a firmware block device.
#[derive(Debug)]
pub struct UefiDisk {
    proto: *mut BlockIoProtocol,
    pub handle: Handle,
    media_id: u32,
    block_size: u32,
    blocks: u64,
    io_align: usize,
    read_only: bool,
    bounce: Vec<u8>,
}

impl Clone for UefiDisk {
    fn clone(&self) -> Self {
        Self {
            bounce: Vec::new(),
            ..*self
        }
    }
}

impl UefiDisk {
    pub fn open(handle: Handle) -> uefi::Result<Self> {
        // SAFETY: GET_PROTOCOL does not take ownership; the firmware keeps
        // the interface alive as long as the device exists, which outlives us.
        let mut sp = unsafe {
            boot::open_protocol::<BlockIO>(
                OpenProtocolParams {
                    handle,
                    agent: boot::image_handle(),
                    controller: None,
                },
                OpenProtocolAttributes::GetProtocol,
            )?
        };
        let bio = sp.get_mut().ok_or(uefi::Status::UNSUPPORTED)?;
        let m = bio.media();
        let (media_id, block_size, blocks, io_align, read_only) = (
            m.media_id(),
            m.block_size(),
            m.last_block().saturating_add(1),
            (m.io_align() as usize).max(1).next_power_of_two(),
            m.is_read_only(),
        );
        let disk = UefiDisk {
            proto: core::ptr::from_mut(bio).cast(),
            handle,
            media_id,
            block_size,
            blocks,
            io_align,
            read_only,
            bounce: Vec::new(),
        };
        core::mem::forget(sp);
        Ok(disk)
    }

    fn aligned(&self, p: *const u8) -> bool {
        (p as usize).is_multiple_of(self.io_align)
    }

    /// Returns an `io_align`-aligned scratch slice of `len` bytes.
    fn bounce(&mut self, len: usize) -> &mut [u8] {
        let need = len + self.io_align;
        if self.bounce.len() < need {
            self.bounce = vec![0u8; need];
        }
        let off = self.bounce.as_ptr().align_offset(self.io_align);
        &mut self.bounce[off..off + len]
    }

    fn raw_read(&self, lba: u64, buf: *mut u8, len: usize) -> Result<()> {
        // SAFETY: `proto` is a live firmware interface; `buf` holds `len` bytes.
        let st =
            unsafe { ((*self.proto).read_blocks)(self.proto, self.media_id, lba, len, buf.cast()) };
        if st.is_success() {
            Ok(())
        } else {
            Err(Error::Io(st.0 as i64))
        }
    }

    fn raw_write(&self, lba: u64, buf: *const u8, len: usize) -> Result<()> {
        // SAFETY: as above.
        let st = unsafe {
            ((*self.proto).write_blocks)(self.proto, self.media_id, lba, len, buf.cast())
        };
        if st.is_success() {
            Ok(())
        } else {
            Err(Error::Io(st.0 as i64))
        }
    }
}

const CHUNK: usize = 1 << 20;

impl BlockDevice for UefiDisk {
    fn block_size(&self) -> u32 {
        self.block_size
    }
    fn num_blocks(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        check_request(self, lba, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        if self.aligned(buf.as_ptr()) {
            return self.raw_read(lba, buf.as_mut_ptr(), buf.len());
        }
        let bs = self.block_size as usize;
        let mut done = 0;
        while done < buf.len() {
            let n = (buf.len() - done).min(CHUNK);
            let l = lba + (done / bs) as u64;
            let b = self.bounce(n).as_mut_ptr();
            self.raw_read(l, b, n)?;
            // SAFETY: `b` points at `n` initialised bytes of our bounce buffer.
            buf[done..done + n].copy_from_slice(unsafe { core::slice::from_raw_parts(b, n) });
            done += n;
        }
        Ok(())
    }
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<()> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        check_request(self, lba, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        if self.aligned(buf.as_ptr()) {
            return self.raw_write(lba, buf.as_ptr(), buf.len());
        }
        let bs = self.block_size as usize;
        let mut done = 0;
        while done < buf.len() {
            let n = (buf.len() - done).min(CHUNK);
            let l = lba + (done / bs) as u64;
            let b = self.bounce(n);
            b.copy_from_slice(&buf[done..done + n]);
            let p = b.as_ptr();
            self.raw_write(l, p, n)?;
            done += n;
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        // SAFETY: live firmware interface.
        let st = unsafe { ((*self.proto).flush_blocks)(self.proto) };
        if st.is_success() {
            Ok(())
        } else {
            Err(Error::Io(st.0 as i64))
        }
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
}
