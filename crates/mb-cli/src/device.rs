//! Opening targets (image files or whole disks) safely, on Linux, macOS
//! and Windows.
//!
//! - Linux: `/dev/sdX`, opened with `O_EXCL` (refused while a partition is
//!   mounted), or through UDisks2 without root (desktop, Flatpak).
//! - macOS: `/dev/diskN` (the raw `/dev/rdiskN` is used); its volumes are
//!   unmounted first with `diskutil unmountDisk`. Needs `sudo`.
//! - Windows: `\\.\PhysicalDriveN` (also `PhysicalDriveN`); its volumes are
//!   locked and dismounted while the tool runs. Needs an administrator
//!   prompt.
use std::fs::{File, OpenOptions};
use std::path::Path;

use anyhow::{Context, Result, bail};
use mb_blockdev::FileDevice;

pub struct Target {
    pub dev: FileDevice,
    pub is_block: bool,
    /// Keeps OS resources (Windows: locked volumes) until the end.
    _guard: os::Guard,
}

/// Opens `path` (an image file or a whole disk) for the tool.
pub fn open(path: &Path, write: bool, sector_size: u32) -> Result<Target> {
    if write {
        crate::output::writing();
    }
    let (file, bs, size, is_block, guard) = match os::disk_path(path) {
        Some(disk) => {
            let d = os::open_disk(&disk, write)?;
            (d.file, d.block_size, d.size, true, d.guard)
        }
        None => {
            let meta = std::fs::metadata(path)
                .with_context(|| format!("cannot open {}", path.display()))?;
            if !meta.is_file() {
                bail!(
                    "{} is neither a disk ({}) nor a regular file",
                    path.display(),
                    os::DISK_EXAMPLE
                );
            }
            let file = OpenOptions::new()
                .read(true)
                .write(write)
                .open(path)
                .with_context(|| format!("cannot open {}", path.display()))?;
            (file, sector_size, meta.len(), false, os::Guard::default())
        }
    };
    if size < 64 << 20 {
        bail!(
            "{} is too small ({} bytes); at least 64 MiB is required",
            path.display(),
            size
        );
    }
    Ok(Target {
        dev: FileDevice::new(file, bs, size, !write),
        is_block,
        _guard: guard,
    })
}

/// An opened whole disk.
struct Disk {
    file: File,
    block_size: u32,
    size: u64,
    guard: os::Guard,
}

/// Asks the OS to re-read the partition table (best effort).
pub fn reread_partitions(t: &Target) {
    if t.is_block {
        os::reread_partitions(t.dev.file());
    }
}

/// Refuses obviously dangerous targets (the disk holding the running
/// system).
pub fn check_not_system_disk(path: &Path) -> Result<()> {
    match os::disk_path(path) {
        Some(disk) => os::check_not_system_disk(&disk),
        None => Ok(()),
    }
}

#[cfg(target_os = "linux")]
mod os {
    use std::fs::{File, OpenOptions};
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result, bail};

    use super::Disk;

    pub const DISK_EXAMPLE: &str = "e.g. /dev/sdb";

    #[derive(Default)]
    pub struct Guard(());

    /// Block devices are disks; anything else is treated as a file. A
    /// `/dev/` path that cannot be inspected (sandbox) is a disk too.
    pub fn disk_path(path: &Path) -> Option<PathBuf> {
        match std::fs::metadata(path) {
            Ok(m) if m.file_type().is_block_device() => Some(path.into()),
            Err(_) if path.starts_with("/dev/") => Some(path.into()),
            _ => None,
        }
    }

    /// Opened with `O_EXCL`, which the kernel refuses while any partition
    /// is mounted or in use. Without the permission to open the node
    /// (not root, or inside a Flatpak sandbox), the device is opened
    /// through UDisks2, which asks for authorization (polkit) and hands
    /// over a file descriptor.
    pub fn open_disk(path: &Path, write: bool) -> Result<Disk> {
        let excl = rustix::fs::OFlags::EXCL.bits() as i32;
        let mut opts = OpenOptions::new();
        opts.read(true).write(write);
        if write {
            opts.custom_flags(excl);
        }
        let file = match opts.open(path) {
            Ok(f) => f,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
                ) =>
            {
                udisks::open(path, write, excl).with_context(|| {
                    format!(
                        "cannot open {} ({e}), nor through UDisks2 \
                         (run as root, or allow the access when asked)",
                        path.display()
                    )
                })?
            }
            Err(e) if write => {
                return Err(e).with_context(|| {
                    format!(
                        "cannot open {} exclusively (is it mounted or in use?)",
                        path.display()
                    )
                });
            }
            Err(e) => return Err(e).with_context(|| format!("cannot open {}", path.display())),
        };
        let meta = file.metadata()?;
        if !meta.file_type().is_block_device() {
            bail!("{} is not a block device", path.display());
        }
        use std::os::unix::fs::MetadataExt;
        if let Some(sys) = sys_dir(&dev_id(meta.rdev()))
            && sys.join("partition").exists()
        {
            bail!(
                "{} is a partition, not a whole disk ({DISK_EXAMPLE})",
                path.display()
            );
        }
        let block_size = rustix::fs::ioctl_blksszget(&file).context("BLKSSZGET")?;
        let size = (&file).seek(SeekFrom::End(0))?;
        Ok(Disk {
            file,
            block_size,
            size,
            guard: Guard(()),
        })
    }

    pub fn reread_partitions(file: &File) {
        const BLKRRPART: rustix::ioctl::Opcode = 0x125F;
        // SAFETY: BLKRRPART takes no argument.
        let r = unsafe { rustix::ioctl::ioctl(file, rustix::ioctl::NoArg::<BLKRRPART>::new()) };
        if let Err(e) = r {
            eprintln!("note: could not re-read the partition table ({e}); replug the drive");
        }
    }

    /// Refuses a disk if it, one of its partitions, or anything built on
    /// them (device mapper: LVM, dm-crypt; md RAID; recursively, through
    /// `holders` in sysfs) is mounted or used as swap. Devices are compared
    /// by number, not by name. Btrfs and ZFS pools spanning several disks
    /// show one device in the mount table; the kernel refuses their other
    /// members to the exclusive open (`O_EXCL`), as it does any partition
    /// in use.
    pub fn check_not_system_disk(path: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        // Not visible (sandbox): the exclusive open still refuses disks in
        // use.
        let Ok(meta) = std::fs::metadata(path) else {
            return Ok(());
        };
        let Some(sys) = sys_dir(&dev_id(meta.rdev())) else {
            return Ok(());
        };
        if sys.join("partition").exists() {
            bail!(
                "{} is a partition, not a whole disk ({DISK_EXAMPLE})",
                path.display()
            );
        }
        let mut tree = Vec::new();
        stack(&sys, &mut tree, 0);
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let swaps = std::fs::read_to_string("/proc/swaps").unwrap_or_default();
        for (id, what) in in_use(&mounts, &swaps) {
            if let Some((_, name)) = tree.iter().find(|(t, _)| *t == id) {
                if what.ends_with(" mounted on /") {
                    bail!(
                        "{} holds the running system: {name} ({what})",
                        path.display()
                    );
                }
                bail!(
                    "{} is in use: {name} ({what}); unmount it first",
                    path.display()
                );
            }
        }
        Ok(())
    }

    /// `major:minor`, as sysfs and mountinfo write device numbers.
    fn dev_id(dev: u64) -> String {
        format!("{}:{}", rustix::fs::major(dev), rustix::fs::minor(dev))
    }

    /// The sysfs directory of a block device.
    fn sys_dir(id: &str) -> Option<PathBuf> {
        std::fs::canonicalize(format!("/sys/dev/block/{id}")).ok()
    }

    /// The device of `dir`, its partitions, and their holders,
    /// recursively: (`major:minor`, name).
    pub(super) fn stack(dir: &Path, out: &mut Vec<(String, String)>, depth: u32) {
        let Ok(id) = std::fs::read_to_string(dir.join("dev")) else {
            return;
        };
        let id = id.trim().to_string();
        if depth > 16 || out.iter().any(|(i, _)| *i == id) {
            return;
        }
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.push((id, name));
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.path().join("partition").exists() {
                stack(&e.path(), out, depth + 1);
            }
        }
        for e in std::fs::read_dir(dir.join("holders"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Ok(p) = std::fs::canonicalize(e.path()) {
                stack(&p, out, depth + 1);
            }
        }
    }

    /// Devices in use, by `major:minor`, with what uses them: mounted file
    /// systems (the device number mountinfo gives, and its source's, which
    /// differs for btrfs) and swap devices.
    pub(super) fn in_use(mountinfo: &str, swaps: &str) -> Vec<(String, String)> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let block = |p: &str| {
            std::fs::metadata(p)
                .ok()
                .filter(|m| m.file_type().is_block_device())
                .map(|m| dev_id(m.rdev()))
        };
        let mut out = Vec::new();
        for line in mountinfo.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            let (Some(id), Some(mnt)) = (f.get(2), f.get(4)) else {
                continue;
            };
            let src = f
                .iter()
                .position(|x| *x == "-")
                .and_then(|i| f.get(i + 2))
                .copied()
                .unwrap_or("");
            let what = format!("{src} mounted on {mnt}");
            out.push((id.to_string(), what.clone()));
            if let Some(sid) = block(src).filter(|s| s != id) {
                out.push((sid, what));
            }
        }
        for line in swaps.lines().skip(1) {
            if let Some(dev) = line.split_whitespace().next()
                && let Some(id) = block(dev)
            {
                out.push((id, format!("{dev} used as swap")));
            }
        }
        out
    }

    /// Block devices through UDisks2 (`org.freedesktop.UDisks2.Block.OpenDevice`).
    mod udisks {
        use std::collections::HashMap;
        use std::fs::File;
        use std::path::Path;

        use anyhow::{Context, Result, bail};
        use zbus::{Connection, OwnedFd, OwnedObjectPath, Variant};

        const DEST: &str = "org.freedesktop.UDisks2";

        pub fn open(path: &Path, write: bool, excl: i32) -> Result<File> {
            zbus::block_on(open_async(path, write, excl))
        }

        async fn open_async(path: &Path, write: bool, excl: i32) -> Result<File> {
            let conn = Connection::system().await.context("no D-Bus system bus")?;
            let dev = path.to_str().context("non UTF-8 device path")?;
            let spec = HashMap::from([("path", Variant::from(dev))]);
            let none: HashMap<&str, Variant> = HashMap::new();
            let reply = conn
                .call_method(
                    Some(DEST),
                    "/org/freedesktop/UDisks2/Manager",
                    Some("org.freedesktop.UDisks2.Manager"),
                    "ResolveDevice",
                    &(spec, &none),
                )
                .await
                .context("UDisks2 is not available")?;
            let objects: Vec<OwnedObjectPath> = reply.body().deserialize()?;
            let object = objects
                .first()
                .with_context(|| format!("UDisks2 does not know {dev}"))?;
            if conn
                .call_method(
                    Some(DEST),
                    object.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.freedesktop.UDisks2.Partition", "Number"),
                )
                .await
                .is_ok()
            {
                bail!("{dev} is a partition, not a whole disk");
            }
            let mut opts: HashMap<&str, Variant> = HashMap::new();
            if write {
                opts.insert("flags", Variant::from(excl));
            }
            let mode = if write { "rw" } else { "r" };
            let reply = conn
                .call_method(
                    Some(DEST),
                    object.as_str(),
                    Some("org.freedesktop.UDisks2.Block"),
                    "OpenDevice",
                    &(mode, opts),
                )
                .await
                .context("UDisks2 refused to open the device")?;
            let fd: OwnedFd = reply.body().deserialize()?;
            Ok(File::from(std::os::fd::OwnedFd::from(fd)))
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::FileTypeExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use anyhow::{Context, Result, bail};

    use super::Disk;

    pub const DISK_EXAMPLE: &str = "e.g. /dev/disk4, see `diskutil list`";

    #[derive(Default)]
    pub struct Guard(());

    /// `/dev/diskN` or `/dev/rdiskN` (whole disks only): the raw node,
    /// much faster than the buffered one.
    pub fn disk_path(path: &Path) -> Option<PathBuf> {
        let s = path.to_str()?;
        let n = s
            .strip_prefix("/dev/rdisk")
            .or_else(|| s.strip_prefix("/dev/disk"))?;
        (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .then(|| PathBuf::from(format!("/dev/rdisk{n}")))
    }

    /// `/dev/diskN` for `diskutil`.
    fn whole(path: &Path) -> String {
        path.to_string_lossy().replace("/dev/rdisk", "/dev/disk")
    }

    const DISKUTIL: &str = "/usr/sbin/diskutil";

    pub fn open_disk(path: &Path, write: bool) -> Result<Disk> {
        if write {
            // The volumes must not be mounted while their sectors change.
            let out = Command::new(DISKUTIL)
                .args(["unmountDisk", &whole(path)])
                .output()
                .context("running diskutil")?;
            if !out.status.success() {
                bail!(
                    "cannot unmount the volumes of {}: {}",
                    whole(path),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(write)
            .open(path)
            .with_context(|| {
                format!(
                    "cannot open {} (run with sudo; is it in use?)",
                    path.display()
                )
            })?;
        if !file.metadata()?.file_type().is_char_device() {
            bail!("{} is not a disk", path.display());
        }
        // <sys/disk.h>: DKIOCGETBLOCKSIZE _IOR('d', 24, uint32_t),
        // DKIOCGETBLOCKCOUNT _IOR('d', 25, uint64_t).
        const BLOCKSIZE: rustix::ioctl::Opcode = rustix::ioctl::opcode::read::<u32>(b'd', 24);
        const BLOCKCOUNT: rustix::ioctl::Opcode = rustix::ioctl::opcode::read::<u64>(b'd', 25);
        // SAFETY: both return a plain integer of the given type.
        let block_size =
            unsafe { rustix::ioctl::ioctl(&file, rustix::ioctl::Getter::<BLOCKSIZE, u32>::new()) }
                .context("DKIOCGETBLOCKSIZE")?;
        let count =
            unsafe { rustix::ioctl::ioctl(&file, rustix::ioctl::Getter::<BLOCKCOUNT, u64>::new()) }
                .context("DKIOCGETBLOCKCOUNT")?;
        let size = count
            .checked_mul(u64::from(block_size))
            .context("disk size overflow")?;
        Ok(Disk {
            file,
            block_size,
            size,
            guard: Guard(()),
        })
    }

    pub fn reread_partitions(_file: &File) {
        // macOS re-reads the table when the raw device is closed (and may
        // mount the new volumes).
    }

    /// Runs `/usr/sbin/diskutil info <target>` and parses the whole disks it references.
    fn diskutil_info_disks(target: &str) -> Result<Vec<String>> {
        let out = Command::new(DISKUTIL)
            .args(["info", target])
            .output()
            .with_context(|| format!("running {DISKUTIL} info {target}"))?;
        if !out.status.success() {
            bail!(
                "{DISKUTIL} info {target} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(parse_system_disks(&String::from_utf8_lossy(&out.stdout)))
    }

    /// The disks (and, for APFS containers, their underlying physical stores)
    /// holding `/` and `/System/Volumes/Data`. Fails closed if `/` cannot be
    /// resolved.
    fn system_disks() -> Result<Vec<String>> {
        let mut disks = diskutil_info_disks("/")
            .context("cannot determine which disk holds /; refusing to write")?;
        if let Ok(data) = diskutil_info_disks("/System/Volumes/Data") {
            for d in data {
                if !disks.contains(&d) {
                    disks.push(d);
                }
            }
        }
        // On APFS, `diskutil info /` often reports only the synthesized
        // container (`Part of Whole: disk3`); query each discovered whole disk
        // so its `APFS Physical Store` backing disk (e.g. `disk0s2` -> `/dev/disk0`)
        // is also protected.
        let mut i = 0;
        while i < disks.len() {
            let cur = disks[i].clone();
            if let Ok(extra) = diskutil_info_disks(&cur) {
                for d in extra {
                    if !disks.contains(&d) {
                        disks.push(d);
                    }
                }
            }
            i += 1;
        }
        if disks.is_empty() {
            bail!("cannot determine which disk holds /; refusing to write");
        }
        Ok(disks)
    }

    /// Whole disks named by `diskutil info` ("Part of Whole", "APFS
    /// Container", "APFS Physical Store(s)"): `disk0s2` gives `/dev/disk0`.
    pub(super) fn parse_system_disks(text: &str) -> Vec<String> {
        let mut disks = Vec::new();
        for line in text.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let key = key.trim();
            if key != "Part of Whole"
                && key != "APFS Container"
                && !key.starts_with("APFS Physical Store")
            {
                continue;
            }
            for v in value.split(',') {
                let v = v.trim().trim_start_matches("/dev/");
                let Some(n) = v.strip_prefix("disk") else {
                    continue;
                };
                let digits = n.bytes().take_while(u8::is_ascii_digit).count();
                if digits > 0 {
                    let d = format!("/dev/disk{}", &n[..digits]);
                    if !disks.contains(&d) {
                        disks.push(d);
                    }
                }
            }
        }
        disks
    }

    pub fn check_not_system_disk(path: &Path) -> Result<()> {
        let me = whole(path);
        if system_disks()?.contains(&me) {
            bail!("{me} holds the running system");
        }
        Ok(())
    }
}

#[cfg(windows)]
mod os {
    use std::fs::{File, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result, bail};
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, FindFirstVolumeW, FindNextVolumeW,
        FindVolumeClose, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DISK_GEOMETRY, FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, GET_LENGTH_INFORMATION,
        IOCTL_DISK_GET_DRIVE_GEOMETRY, IOCTL_DISK_GET_LENGTH_INFO, IOCTL_DISK_UPDATE_PROPERTIES,
    };

    use super::Disk;

    pub const DISK_EXAMPLE: &str =
        r"e.g. \\.\PhysicalDrive2, see Get-Disk in PowerShell or diskpart's list disk";

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;

    /// Volumes of the target disk, locked and dismounted while the tool
    /// works on it (Windows refuses writes to a mounted volume's sectors).
    /// Closing the handles unlocks them; Windows then mounts what it finds.
    #[derive(Default)]
    pub struct Guard(Vec<OwnedHandle>);

    /// `\\.\PhysicalDriveN`, `PhysicalDriveN` (any case) or `\\?\…`.
    pub fn disk_path(path: &Path) -> Option<PathBuf> {
        let s = path.to_str()?;
        let rest = s
            .strip_prefix(r"\\.\")
            .or_else(|| s.strip_prefix(r"\\?\"))
            .unwrap_or(s);
        let n = rest
            .get(..13)
            .filter(|p| p.eq_ignore_ascii_case("PhysicalDrive"))
            .map(|_| &rest[13..])?;
        (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .then(|| PathBuf::from(format!(r"\\.\PhysicalDrive{n}")))
    }

    fn number(path: &Path) -> u32 {
        let s = path.to_string_lossy();
        s[s.len() - s.bytes().rev().take_while(u8::is_ascii_digit).count()..]
            .parse()
            .unwrap_or(u32::MAX)
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// `DeviceIoControl` returning a plain value.
    unsafe fn ioctl_get<T: Default>(h: HANDLE, code: u32) -> std::io::Result<T> {
        let mut out = T::default();
        let mut n = 0u32;
        // SAFETY: `out` is writable for size_of::<T>() bytes.
        let ok = unsafe {
            DeviceIoControl(
                h,
                code,
                std::ptr::null(),
                0,
                (&raw mut out).cast(),
                size_of::<T>() as u32,
                &mut n,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(out)
        }
    }

    fn ioctl_none(h: HANDLE, code: u32) -> std::io::Result<()> {
        let mut n = 0u32;
        // SAFETY: no buffers.
        let ok = unsafe {
            DeviceIoControl(
                h,
                code,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut n,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Every volume (`\\?\Volume{…}`, with or without a drive letter) and
    /// the disks it spans.
    fn volumes() -> Vec<(String, Vec<u32>)> {
        let mut out = Vec::new();
        let mut name = [0u16; 260];
        // SAFETY: `name` is a writable buffer of the given length.
        let find = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
        if find == INVALID_HANDLE_VALUE {
            return out;
        }
        loop {
            let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            let v = String::from_utf16_lossy(&name[..len]);
            // Without the trailing backslash: the volume, not its root dir.
            let v = v.trim_end_matches('\\').to_string();
            if let Ok(disks) = volume_disks(&v) {
                out.push((v, disks));
            }
            // SAFETY: as above.
            if unsafe { FindNextVolumeW(find, name.as_mut_ptr(), name.len() as u32) } == 0 {
                break;
            }
        }
        // SAFETY: `find` came from FindFirstVolumeW.
        unsafe { FindVolumeClose(find) };
        out
    }

    fn open_volume(v: &str, access: u32) -> Option<OwnedHandle> {
        let w = wide(v);
        // SAFETY: `w` is NUL-terminated.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        // SAFETY: a valid handle we now own.
        (h != INVALID_HANDLE_VALUE).then(|| unsafe { OwnedHandle::from_raw_handle(h) })
    }

    fn volume_disks(v: &str) -> Result<Vec<u32>> {
        const ERROR_MORE_DATA: i32 = 234;
        const MAX_EXTENTS: usize = 4096;
        let h = open_volume(v, 0).ok_or_else(|| {
            anyhow::anyhow!(
                "cannot open volume {v}: {}",
                std::io::Error::last_os_error()
            )
        })?;
        // Header (count, padding) and initially up to 16 extents of 24 bytes.
        let mut cap = 16usize;
        for _ in 0..2 {
            let mut buf = vec![0u64; 1 + cap * 3];
            let mut n = 0u32;
            // SAFETY: `buf` is writable for its byte length.
            let ok = unsafe {
                DeviceIoControl(
                    h.as_raw_handle(),
                    IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
                    std::ptr::null(),
                    0,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * size_of::<u64>()) as u32,
                    &mut n,
                    std::ptr::null_mut(),
                )
            };
            if ok != 0 {
                let count = (buf[0] as u32 as usize).min(cap);
                return Ok((0..count).map(|i| buf[1 + i * 3] as u32).collect());
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_MORE_DATA) {
                let needed = (buf[0] as u32 as usize).clamp(cap + 1, MAX_EXTENTS);
                if needed > cap {
                    cap = needed;
                    continue;
                }
            }
            return Err(err)
                .with_context(|| format!("IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS on {v}"));
        }
        bail!("volume {v} has more than {MAX_EXTENTS} disk extents");
    }

    pub fn open_disk(path: &Path, write: bool) -> Result<Disk> {
        let disk = number(path);
        let mut guard = Guard::default();
        if write {
            for (v, disks) in volumes() {
                if !disks.contains(&disk) {
                    continue;
                }
                let h = open_volume(&v, GENERIC_READ | GENERIC_WRITE)
                    .with_context(|| format!("cannot open volume {v} (run as administrator)"))?;
                ioctl_none(h.as_raw_handle(), FSCTL_LOCK_VOLUME).with_context(|| {
                    format!("volume {v} is in use (close the programs using it)")
                })?;
                ioctl_none(h.as_raw_handle(), FSCTL_DISMOUNT_VOLUME)
                    .with_context(|| format!("cannot dismount volume {v}"))?;
                guard.0.push(h);
            }
        }
        let file: File = OpenOptions::new()
            .read(true)
            .write(write)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
            .with_context(|| format!("cannot open {} (run as administrator)", path.display()))?;
        let h = file.as_raw_handle();
        // SAFETY: both structures are plain data.
        let geom: DISK_GEOMETRY = unsafe { ioctl_get(h, IOCTL_DISK_GET_DRIVE_GEOMETRY) }
            .context("IOCTL_DISK_GET_DRIVE_GEOMETRY")?;
        if geom.BytesPerSector == 0 {
            bail!("{} reported a zero sector size", path.display());
        }
        let len: GET_LENGTH_INFORMATION = unsafe { ioctl_get(h, IOCTL_DISK_GET_LENGTH_INFO) }
            .context("IOCTL_DISK_GET_LENGTH_INFO")?;
        if len.Length <= 0 {
            bail!("{} reported invalid length {}", path.display(), len.Length);
        }
        Ok(Disk {
            file,
            block_size: geom.BytesPerSector,
            size: len.Length as u64,
            guard,
        })
    }

    pub fn reread_partitions(file: &File) {
        if let Err(e) = ioctl_none(file.as_raw_handle(), IOCTL_DISK_UPDATE_PROPERTIES) {
            eprintln!("note: could not re-read the partition table ({e}); replug the drive");
        }
    }

    /// Refuses the disks holding the system drive, the Windows directory,
    /// the firmware's system partition (the ESP the machine boots from)
    /// and page files. Fails closed if neither the system drive nor the
    /// Windows directory can be resolved to a physical disk.
    pub fn check_not_system_disk(path: &Path) -> Result<()> {
        let disk = number(path);
        let mut uses: Vec<(String, Vec<u32>)> = Vec::new();
        let letter = |d: &str| format!(r"\\.\{}", d.get(..2).unwrap_or("C:"));
        let sys = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let mut resolved_system = false;
        if let Ok(disks) = volume_disks(&letter(&sys))
            && !disks.is_empty()
        {
            resolved_system = true;
            uses.push((format!("the system drive {sys}"), disks));
        }
        if let Some(win) = windows_dir().filter(|w| w.get(1..2) == Some(":"))
            && let Ok(disks) = volume_disks(&letter(&win))
            && !disks.is_empty()
        {
            resolved_system = true;
            uses.push((format!("the Windows directory {win}"), disks));
        }
        if !resolved_system {
            bail!(
                "cannot determine which disk holds Windows ({sys}); refusing to write \
                 (run as administrator)"
            );
        }
        // \Device\HarddiskVolumeN: the volume whose DOS device names it.
        if let Some(part) = reg_strings(r"SYSTEM\Setup", "SystemPartition")
            .into_iter()
            .next()
        {
            for (v, disks) in volumes() {
                let id = v.trim_start_matches(r"\\?\");
                if dos_device(id).is_some_and(|d| d.eq_ignore_ascii_case(&part)) {
                    uses.push((format!("the boot partition {part}"), disks));
                }
            }
        }
        // \??\C:\pagefile.sys
        for f in reg_strings(
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management",
            "ExistingPageFiles",
        ) {
            let f = f.trim_start_matches(r"\??\");
            if f.get(1..2) == Some(":")
                && let Ok(disks) = volume_disks(&letter(f))
            {
                uses.push((format!("the page file {f}"), disks));
            }
        }
        for (what, disks) in uses {
            if disks.contains(&disk) {
                bail!("{} holds {what} (running system)", path.display());
            }
        }
        Ok(())
    }

    fn windows_dir() -> Option<String> {
        use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;
        let mut buf = [0u16; 260];
        // SAFETY: `buf` is writable for its length.
        let n = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        (n > 0 && n < buf.len()).then(|| String::from_utf16_lossy(&buf[..n]))
    }

    /// The NT device name a DOS device (e.g. `Volume{…}`) links to.
    fn dos_device(name: &str) -> Option<String> {
        use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
        let w = wide(name);
        let mut buf = [0u16; 1024];
        // SAFETY: `w` is NUL-terminated, `buf` writable for its length.
        let n = unsafe { QueryDosDeviceW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        let n = n as usize;
        if n == 0 || n > buf.len() {
            return None;
        }
        let end = buf[..n].iter().position(|&c| c == 0).unwrap_or(n);
        Some(String::from_utf16_lossy(&buf[..end]))
    }

    /// A REG_SZ or REG_MULTI_SZ value under HKEY_LOCAL_MACHINE, as strings.
    fn reg_strings(key: &str, value: &str) -> Vec<String> {
        use windows_sys::Win32::System::Registry::{
            HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RRF_RT_REG_SZ, RegGetValueW,
        };
        let (k, v) = (wide(key), wide(value));
        let mut buf = vec![0u16; 8192];
        let mut bytes = (buf.len() * 2) as u32;
        // SAFETY: NUL-terminated names; `buf` is writable for `bytes`.
        let r = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                k.as_ptr(),
                v.as_ptr(),
                RRF_RT_REG_SZ | RRF_RT_REG_MULTI_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if r != 0 {
            return Vec::new();
        }
        buf.truncate((bytes as usize / 2).min(buf.len()));
        buf.split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::os::disk_path;

    #[test]
    fn regular_files_are_not_disks() {
        let f = std::env::temp_dir().join("mb-device-test.img");
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(disk_path(&f), None);
        std::fs::remove_file(f).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_in_use() {
        let info = "22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/nonexistent-x rw\n\
                    40 22 0:31 / /home rw - btrfs /dev/nonexistent-y rw,space_cache\n";
        let used = super::os::in_use(info, "Filename Type Size Used Priority\n");
        assert_eq!(used[0].0, "8:2");
        assert!(used[0].1.contains("/dev/nonexistent-x mounted on /"));
        assert_eq!(used[1].0, "0:31");
        // The disk holding / here (read-only checks: nothing is opened).
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let root = mounts.lines().find_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            (f.get(4) == Some(&"/")).then(|| f[2].to_string())
        });
        let Some(dir) =
            root.and_then(|id| std::fs::canonicalize(format!("/sys/dev/block/{id}")).ok())
        else {
            return; // / is not on a block device here
        };
        // The whole disk: the partition's parent, else the device itself.
        let disk = if dir.join("partition").exists() {
            dir.parent().unwrap().to_path_buf()
        } else {
            dir
        };
        let node = std::path::Path::new("/dev").join(disk.file_name().unwrap());
        if node.exists() {
            let e = super::check_not_system_disk(&node).unwrap_err();
            assert!(format!("{e}").contains("mounted on /"), "{e}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_paths() {
        // Not inspectable (missing, sandbox): treated as a disk.
        assert_eq!(
            disk_path(Path::new("/dev/mb-missing")),
            Some(PathBuf::from("/dev/mb-missing"))
        );
        assert_eq!(disk_path(Path::new("/nonexistent/x.img")), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_paths() {
        assert_eq!(
            disk_path(Path::new("/dev/disk4")),
            Some(PathBuf::from("/dev/rdisk4"))
        );
        assert_eq!(
            disk_path(Path::new("/dev/rdisk12")),
            Some(PathBuf::from("/dev/rdisk12"))
        );
        assert_eq!(disk_path(Path::new("/dev/disk4s1")), None);
        let info = "   Part of Whole:             disk3\n   APFS Physical Store:       disk0s2\n";
        assert_eq!(
            super::os::parse_system_disks(info),
            ["/dev/disk3", "/dev/disk0"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths() {
        for p in [
            r"\\.\PhysicalDrive2",
            "physicaldrive2",
            r"\\?\PHYSICALDRIVE2",
        ] {
            assert_eq!(
                disk_path(Path::new(p)),
                Some(PathBuf::from(r"\\.\PhysicalDrive2")),
                "{p}"
            );
        }
        assert_eq!(disk_path(Path::new("PhysicalDrive")), None);
        assert_eq!(disk_path(Path::new(r"C:\stick.img")), None);
    }
}
