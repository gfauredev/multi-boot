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

/// A power cut at the Nth write (`MB_FAULT_WRITES=N`): the first half of
/// that write's blocks reach the device, then the process ends at once,
/// with no further write, flush or clean-up (feature `fault-injection`).
/// `MB_FAULT_WRITES=0` cuts nothing and reports each write on stderr.
#[cfg(feature = "fault-injection")]
fn power_cut(f: &File, buf: &[u8], pos: u64, block_size: u32) {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    static LEFT: OnceLock<Option<AtomicU64>> = OnceLock::new();
    let left = LEFT.get_or_init(|| {
        std::env::var("MB_FAULT_WRITES")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(AtomicU64::new)
    });
    let Some(left) = left else { return };
    let n = left.fetch_sub(1, Ordering::SeqCst);
    if n == 0 {
        // MB_FAULT_WRITES=0: no cut, every write counted on stderr.
        left.store(0, Ordering::SeqCst);
        eprintln!("MB_FAULT_WRITES: write");
    } else if n == 1 {
        let blocks = buf.len() / block_size as usize;
        let torn = &buf[..blocks / 2 * block_size as usize];
        let _ = write_at(f, torn, pos);
        eprintln!("MB_FAULT_WRITES: power cut");
        std::process::exit(99);
    }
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
        #[cfg(feature = "fault-injection")]
        power_cut(
            &self.file,
            buf,
            lba * u64::from(self.block_size),
            self.block_size,
        );
        write_at(&self.file, buf, lba * u64::from(self.block_size)).map_err(io)
    }
    fn flush(&mut self) -> Result<()> {
        sync(&self.file).map_err(io)
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
}
