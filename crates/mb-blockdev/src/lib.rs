//! Block device abstraction shared by the firmware app and the host tool.
//!
//! A [`BlockDevice`] exposes fixed-size blocks. Adapters compose devices:
//! [`Slice`] (a partition), [`ExtentMap`] (a file whose bytes live in extents
//! of another device, optionally presented with a different block size) and
//! [`RamDevice`]. [`ReadAt`] adds byte-granular access to any device.
#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

mod extent;
#[cfg(feature = "std")]
mod file;
mod ram;
mod slice;

use alloc::vec::Vec;
use core::fmt;

pub use extent::{Extent, ExtentMap};
#[cfg(feature = "std")]
pub use file::FileDevice;
pub use ram::RamDevice;
pub use slice::Slice;

/// Errors returned by block devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Underlying I/O failure (firmware status or OS error code).
    Io(i64),
    /// Access past the end of the device.
    OutOfRange,
    /// Buffer length or offset not a multiple of the block size.
    Unaligned,
    /// Write to a read-only device.
    ReadOnly,
    /// Any other failure.
    Other(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(code) => write!(f, "I/O error ({code:#x})"),
            Error::OutOfRange => f.write_str("access beyond end of device"),
            Error::Unaligned => f.write_str("unaligned block access"),
            Error::ReadOnly => f.write_str("device is read-only"),
            Error::Other(s) => f.write_str(s),
        }
    }
}

impl core::error::Error for Error {}

pub type Result<T, E = Error> = core::result::Result<T, E>;

/// A device made of `num_blocks()` blocks of `block_size()` bytes.
pub trait BlockDevice {
    fn block_size(&self) -> u32;
    fn num_blocks(&self) -> u64;
    /// Reads whole blocks starting at `lba`; `buf.len()` must be a multiple of the block size.
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<()>;
    /// Writes whole blocks starting at `lba`; `buf.len()` must be a multiple of the block size.
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<()>;
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
    fn read_only(&self) -> bool {
        false
    }
    /// Size in bytes.
    fn size(&self) -> u64 {
        self.num_blocks()
            .saturating_mul(u64::from(self.block_size()))
    }
}

impl<D: BlockDevice + ?Sized> BlockDevice for &mut D {
    fn block_size(&self) -> u32 {
        (**self).block_size()
    }
    fn num_blocks(&self) -> u64 {
        (**self).num_blocks()
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        (**self).read_blocks(lba, buf)
    }
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<()> {
        (**self).write_blocks(lba, buf)
    }
    fn flush(&mut self) -> Result<()> {
        (**self).flush()
    }
    fn read_only(&self) -> bool {
        (**self).read_only()
    }
}

impl<D: BlockDevice + ?Sized> BlockDevice for alloc::boxed::Box<D> {
    fn block_size(&self) -> u32 {
        (**self).block_size()
    }
    fn num_blocks(&self) -> u64 {
        (**self).num_blocks()
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        (**self).read_blocks(lba, buf)
    }
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<()> {
        (**self).write_blocks(lba, buf)
    }
    fn flush(&mut self) -> Result<()> {
        (**self).flush()
    }
    fn read_only(&self) -> bool {
        (**self).read_only()
    }
}

/// Checks a block request against device bounds and block alignment.
pub fn check_request(dev: &(impl BlockDevice + ?Sized), lba: u64, len: usize) -> Result<()> {
    let bs = dev.block_size() as usize;
    if bs == 0 {
        return Err(Error::Other("zero block size"));
    }
    if !len.is_multiple_of(bs) {
        return Err(Error::Unaligned);
    }
    let blocks = (len / bs) as u64;
    if lba
        .checked_add(blocks)
        .is_none_or(|end| end > dev.num_blocks())
    {
        return Err(Error::OutOfRange);
    }
    Ok(())
}

/// Byte-granular access on top of any block device (read-modify-write for
/// partial blocks).
pub trait ReadAt {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()>;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()>;
}

/// A one-block buffer for partial-block accesses: on the stack for
/// 512-byte blocks, allocated (once per call) for larger ones.
fn scratch<'a>(small: &'a mut [u8; 512], big: &'a mut Vec<u8>, bs: u64) -> &'a mut [u8] {
    if bs as usize <= small.len() {
        &mut small[..bs as usize]
    } else {
        big.resize(bs as usize, 0);
        big
    }
}

impl<D: BlockDevice + ?Sized> ReadAt for D {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let bs = u64::from(self.block_size());
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(Error::OutOfRange)?;
        if end > self.size() {
            return Err(Error::OutOfRange);
        }
        let mut pos = offset;
        let mut done = 0usize;
        let mut small = [0u8; 512];
        let mut big = Vec::new();
        while pos < end {
            let lba = pos / bs;
            let within = (pos % bs) as usize;
            let remaining = (end - pos) as usize;
            if within == 0 && remaining as u64 >= bs {
                // Aligned middle: read straight into the caller's buffer.
                let n = (remaining as u64 / bs * bs) as usize;
                self.read_blocks(lba, &mut buf[done..done + n])?;
                pos += n as u64;
                done += n;
            } else {
                let scratch = scratch(&mut small, &mut big, bs);
                self.read_blocks(lba, scratch)?;
                let n = core::cmp::min(bs as usize - within, remaining);
                buf[done..done + n].copy_from_slice(&scratch[within..within + n]);
                pos += n as u64;
                done += n;
            }
        }
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let bs = u64::from(self.block_size());
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(Error::OutOfRange)?;
        if end > self.size() {
            return Err(Error::OutOfRange);
        }
        let mut pos = offset;
        let mut done = 0usize;
        let mut small = [0u8; 512];
        let mut big = Vec::new();
        while pos < end {
            let lba = pos / bs;
            let within = (pos % bs) as usize;
            let remaining = (end - pos) as usize;
            if within == 0 && remaining as u64 >= bs {
                let n = (remaining as u64 / bs * bs) as usize;
                self.write_blocks(lba, &buf[done..done + n])?;
                pos += n as u64;
                done += n;
            } else {
                let scratch = scratch(&mut small, &mut big, bs);
                self.read_blocks(lba, scratch)?;
                let n = core::cmp::min(bs as usize - within, remaining);
                scratch[within..within + n].copy_from_slice(&buf[done..done + n]);
                self.write_blocks(lba, scratch)?;
                pos += n as u64;
                done += n;
            }
        }
        Ok(())
    }
}
