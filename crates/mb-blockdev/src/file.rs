use std::fs::File;

use crate::{BlockDevice, Error, Result, check_request};

/// A regular file or raw block device node opened by the host tool.
#[derive(Debug)]
pub struct FileDevice {
    file: File,
    block_size: u32,
    size: u64,
    read_only: bool,
}

impl FileDevice {
    pub fn new(file: File, block_size: u32, size: u64, read_only: bool) -> Self {
        Self {
            file,
            block_size,
            size,
            read_only,
        }
    }
    pub fn file(&self) -> &File {
        &self.file
    }
}

#[cfg(unix)]
fn read_at(f: &File, buf: &mut [u8], pos: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, pos)
}
#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], pos: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, pos)
}
// Windows: positioned I/O may be partial (and moves the file pointer,
// which nothing else uses).
#[cfg(windows)]
fn read_at(f: &File, mut buf: &mut [u8], mut pos: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_read(buf, pos)? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => {
                buf = &mut buf[n..];
                pos += n as u64;
            }
        }
    }
    Ok(())
}
#[cfg(windows)]
fn write_at(f: &File, mut buf: &[u8], mut pos: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_write(buf, pos)? {
            0 => return Err(std::io::ErrorKind::WriteZero.into()),
            n => {
                buf = &buf[n..];
                pos += n as u64;
            }
        }
    }
    Ok(())
}

// macOS: File::sync_data is fcntl(F_FULLFSYNC), which raw disk nodes
// (/dev/rdiskN) refuse with ENOTTY; plain fsync(2) works on them (their
// writes are not buffered by the kernel anyway).
#[cfg(target_os = "macos")]
fn sync(f: &File) -> std::io::Result<()> {
    const ENOTTY: i32 = 25;
    const ENOTSUP: i32 = 45;
    match f.sync_data() {
        Err(e) if matches!(e.raw_os_error(), Some(ENOTTY | ENOTSUP)) => {
            rustix::fs::fsync(f).map_err(Into::into)
        }
        r => r,
    }
}
#[cfg(not(target_os = "macos"))]
fn sync(f: &File) -> std::io::Result<()> {
    f.sync_data()
}

fn io(e: std::io::Error) -> Error {
    Error::Io(i64::from(e.raw_os_error().unwrap_or(-1)))
}

impl BlockDevice for FileDevice {
    fn block_size(&self) -> u32 {
        self.block_size
    }
    fn num_blocks(&self) -> u64 {
        self.size / u64::from(self.block_size)
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        check_request(self, lba, buf.len())?;
        read_at(&self.file, buf, lba * u64::from(self.block_size)).map_err(io)
    }
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<()> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        check_request(self, lba, buf.len())?;
        write_at(&self.file, buf, lba * u64::from(self.block_size)).map_err(io)
    }
    fn flush(&mut self) -> Result<()> {
        sync(&self.file).map_err(io)
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
}
