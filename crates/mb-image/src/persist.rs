//! Persistence for live Linux images: a file on the data partition, shown
//! to the booted system as a partition (a second partition window) whose
//! file system label its initramfs looks for, and the kernel argument that
//! turns persistence on.
//!
//! The argument is added without changing the image: the virtual CD gets
//! an [`Overlay`]. Each boot configuration file (`*.cfg`: GRUB, isolinux,
//! syslinux) whose kernel lines need the argument gets a patched copy
//! appended past the end of the image, and its directory records (Rock
//! Ridge/primary and Joliet trees) are repointed there. The image's own
//! boot loader then reads the patched file through the virtual CD.
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use mb_blockdev::{BlockDevice, ReadAt};
use mb_iso::SECTOR;

/// How a live system finds its persistence volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// Ubuntu and derivatives (casper): `persistent`, a volume labelled
    /// `casper-rw`.
    Casper,
    /// Debian live (live-boot): `persistence`, a volume labelled
    /// `persistence` holding `persistence.conf`.
    LiveBoot,
    /// Arch Linux (archiso): `cow_label=` names the volume.
    Archiso,
}

impl Family {
    pub fn name(self) -> &'static str {
        match self {
            Family::Casper => "casper (Ubuntu family)",
            Family::LiveBoot => "live-boot (Debian family)",
            Family::Archiso => "archiso (Arch Linux)",
        }
    }
    /// File system label of the persistence volume.
    pub fn label(self) -> &'static str {
        match self {
            Family::Casper => "casper-rw",
            Family::LiveBoot => "persistence",
            Family::Archiso => "mb-persist",
        }
    }
    /// Kernel arguments that turn persistence on.
    pub fn kernel_args(self) -> String {
        match self {
            Family::Casper => "persistent".into(),
            Family::LiveBoot => "persistence".into(),
            Family::Archiso => alloc::format!("cow_label={}", self.label()),
        }
    }
    /// Files the volume needs at its root.
    pub fn files(self) -> &'static [(&'static str, &'static [u8])] {
        match self {
            Family::LiveBoot => &[("persistence.conf", b"/ union\n")],
            _ => &[],
        }
    }
}

/// The family of a live image, from its top-level directories.
pub fn family(dev: &mut impl ReadAt, iso_len: u64) -> Result<Family, String> {
    let mut top = Vec::new();
    mb_iso::dir::walk(dev, iso_len, |e| {
        if e.is_dir && e.tree == 0 && e.path.matches('/').count() == 1 {
            top.push(e.path[1..].to_ascii_lowercase());
        }
    })
    .map_err(|e| alloc::format!("{e}"))?;
    let has = |n: &str| top.iter().any(|t| t == n);
    if has("casper") {
        Ok(Family::Casper)
    } else if has("live") {
        Ok(Family::LiveBoot)
    } else if has("arch") {
        Ok(Family::Archiso)
    } else if has("liveos") {
        Err("persistence for dracut-based images (Fedora, ...) is not supported yet".into())
    } else {
        Err("no persistence support known for this image (casper, live-boot or archiso)".into())
    }
}

/// Adds `args` to the kernel lines of a boot configuration (GRUB `linux`,
/// `linuxefi`, `linux16`; isolinux/syslinux `append`), unless already
/// there. `None` when nothing changes.
pub fn patch_cfg(text: &str, args: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len() + 256);
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        let (body, end) = match line.strip_suffix("\r\n") {
            Some(b) => (b, "\r\n"),
            None => match line.strip_suffix('\n') {
                Some(b) => (b, "\n"),
                None => (line, ""),
            },
        };
        let word = body
            .trim_start()
            .split(|c: char| c.is_ascii_whitespace())
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let kernel_line = matches!(word.as_str(), "linux" | "linuxefi" | "linux16" | "append");
        // Split off an inline `#` comment (outside quotes) and trailing `\`
        // continuation so arguments land on the active command line.
        let mut comment_at = body.len();
        let mut quote = None;
        for (idx, ch) in body.char_indices() {
            if let Some(q) = quote {
                if ch == q {
                    quote = None;
                }
            } else if ch == '\'' || ch == '"' {
                quote = Some(ch);
            } else if ch == '#'
                && (idx == 0 || body[..idx].ends_with(|c: char| c.is_ascii_whitespace()))
            {
                comment_at = idx;
                break;
            }
        }
        let code = &body[..comment_at];
        let comment = &body[comment_at..];
        let trimmed_code = code.trim_end();
        let (active, cont) = match trimmed_code.strip_suffix('\\') {
            Some(before) if comment.is_empty() => (before.trim_end(), " \\"),
            _ => (trimmed_code, ""),
        };
        let has = |a: &str| active.split_ascii_whitespace().any(|w| w == a);
        if kernel_line && active.trim() != word && !args.split(' ').all(has) {
            out.push_str(active);
            for a in args.split(' ').filter(|a| !has(a)) {
                out.push(' ');
                out.push_str(a);
            }
            out.push_str(cont);
            if !comment.is_empty() {
                out.push(' ');
                out.push_str(comment);
            }
            out.push_str(end);
            changed = true;
        } else {
            out.push_str(line);
        }
    }
    changed.then_some(out)
}

/// Replacement sectors (2048 bytes) for the virtual CD, some past the end
/// of the image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overlay {
    pub sectors: BTreeMap<u64, Vec<u8>>,
    /// Size of the overlaid image, in bytes.
    pub len: u64,
    /// The patched files (paths in the primary tree).
    pub patched: Vec<String>,
}

/// Configuration files at most this large are patched.
const MAX_CFG: u32 = 256 << 10;

/// Builds the overlay that adds `args` to every boot configuration file.
pub fn overlay(dev: &mut impl ReadAt, iso_len: u64, args: &str) -> Result<Overlay, String> {
    overlay_with(dev, iso_len, |text| patch_cfg(text, args))
}

/// Builds the overlay that replaces every boot configuration file (`*.cfg`)
/// with `patch`'s version of it (`None`: unchanged).
pub fn overlay_with(
    dev: &mut impl ReadAt,
    iso_len: u64,
    mut patch: impl FnMut(&str) -> Option<String>,
) -> Result<Overlay, String> {
    let err = |e: mb_iso::Error| alloc::format!("{e}");
    // Every record of every .cfg file, by extent.
    let mut files: BTreeMap<u32, (u32, Vec<u64>, String)> = BTreeMap::new();
    mb_iso::dir::walk(dev, iso_len, |e| {
        if !e.is_dir && e.size <= MAX_CFG && e.path.to_ascii_lowercase().ends_with(".cfg") {
            let f = files
                .entry(e.extent)
                .or_insert((e.size, Vec::new(), e.path.clone()));
            f.1.push(e.record_at);
            if e.tree == 0 {
                f.2 = e.path.clone();
            }
        }
    })
    .map_err(err)?;
    let init_len = iso_len
        .div_ceil(SECTOR)
        .checked_mul(SECTOR)
        .ok_or("image too large")?;
    let mut ov = Overlay {
        len: init_len,
        ..Overlay::default()
    };
    for (extent, (size, records, path)) in files {
        let start = u64::from(extent) * SECTOR;
        if start
            .checked_add(u64::from(size))
            .is_none_or(|end| end > iso_len)
        {
            continue;
        }
        let mut data = vec![0u8; size as usize];
        dev.read_at(start, &mut data)
            .map_err(|e| alloc::format!("{e}"))?;
        let Ok(text) = core::str::from_utf8(&data) else {
            continue;
        };
        let Some(new) = patch(text) else {
            continue;
        };
        let new = new.into_bytes();
        let at = ov.len / SECTOR;
        let new_extent = u32::try_from(at).map_err(|_| "image too large")?;
        for (i, chunk) in new.chunks(SECTOR as usize).enumerate() {
            let mut s = vec![0u8; SECTOR as usize];
            s[..chunk.len()].copy_from_slice(chunk);
            ov.sectors.insert(at + i as u64, s);
        }
        let add = (new.len() as u64)
            .div_ceil(SECTOR)
            .max(1)
            .checked_mul(SECTOR)
            .ok_or("image too large")?;
        ov.len = ov.len.checked_add(add).ok_or("image too large")?;
        for rec in records {
            let lba = rec / SECTOR;
            if let alloc::collections::btree_map::Entry::Vacant(v) = ov.sectors.entry(lba) {
                let mut s = vec![0u8; SECTOR as usize];
                let off = lba * SECTOR;
                let n = iso_len.saturating_sub(off).min(SECTOR) as usize;
                dev.read_at(off, &mut s[..n])
                    .map_err(|e| alloc::format!("{e}"))?;
                v.insert(s);
            }
            let s = ov.sectors.get_mut(&lba).unwrap();
            let off = (rec % SECTOR) as usize;
            mb_iso::dir::repoint(&mut s[off..off + 34], new_extent, new.len() as u32);
        }
        ov.patched.push(path);
    }
    // Update ISO 9660 Volume Space Size in PVD/SVD so strict readers accept
    // the appended sectors past the original image end.
    if !ov.patched.is_empty() {
        let new_blocks = u32::try_from(ov.len / SECTOR).map_err(|_| "image too large")?;
        for lba in 16u64..64 {
            let off = lba * SECTOR;
            if off + SECTOR > iso_len {
                break;
            }
            let mut s = vec![0u8; SECTOR as usize];
            if dev.read_at(off, &mut s).is_err() || &s[1..6] != b"CD001" {
                break;
            }
            match s[0] {
                1 | 2 => {
                    s[80..84].copy_from_slice(&new_blocks.to_le_bytes());
                    s[84..88].copy_from_slice(&new_blocks.to_be_bytes());
                    ov.sectors.insert(lba, s);
                }
                255 => break,
                _ => {}
            }
        }
    }
    Ok(ov)
}

/// An image's persistence, ready for a boot.
#[derive(Debug, Clone)]
pub struct Persistence {
    /// The file, on the data partition.
    pub path: String,
    /// Its byte offset on the disk and length.
    pub offset: u64,
    pub len: u64,
    pub family: Family,
    pub overlay: Overlay,
}

impl Persistence {
    /// Its partition window: a writable Linux file system partition.
    pub fn window(&self, block_size: u64, nonce: u64) -> mb_gpt::WindowSpec {
        let bs = block_size.max(1);
        let first = self.offset / bs;
        let last = self
            .offset
            .saturating_add(self.len)
            .checked_div(bs)
            .unwrap_or(0)
            .saturating_sub(1);
        mb_gpt::WindowSpec {
            label: "persistence".into(),
            type_guid: mb_gpt::Guid::LINUX_FS,
            unique_guid: mb_gpt::Guid::window(nonce, b"mbwpers\0"),
            attributes: 0,
            first,
            last,
        }
    }
}

/// Persistence files must start on, and are used in, whole multiples of
/// this many bytes of the disk (the ext2 block size).
pub const FILE_ALIGN: u64 = 4096;

/// Resolves the persistence of an ISO: `file` is the persistence file's
/// (disk byte offset, length), or why it cannot be used.
pub fn prepare(
    path: &str,
    file: Result<(u64, u64), String>,
    iso: &mut impl ReadAt,
    iso_len: u64,
) -> Result<Persistence, String> {
    let (offset, len) = file.map_err(|e| alloc::format!("{path}: {e}"))?;
    if len < 8 << 20 || !offset.is_multiple_of(FILE_ALIGN) {
        return Err(alloc::format!("{path}: not a persistence file"));
    }
    let family = family(iso, iso_len)?;
    let overlay = overlay(iso, iso_len, &family.kernel_args())?;
    if overlay.patched.is_empty() {
        return Err("no boot configuration (*.cfg) on the ISO 9660 file system to patch".into());
    }
    Ok(Persistence {
        path: path.into(),
        offset,
        len: len / FILE_ALIGN * FILE_ALIGN,
        family,
        overlay,
    })
}

/// The image seen through an overlay (2048-byte blocks).
#[derive(Debug)]
pub struct Overlaid<D> {
    pub dev: D,
    pub overlay: Overlay,
    /// Size of the underlying image, in bytes.
    pub base_len: u64,
}

impl<D: BlockDevice> BlockDevice for Overlaid<D> {
    fn block_size(&self) -> u32 {
        SECTOR as u32
    }
    fn num_blocks(&self) -> u64 {
        self.overlay.len / SECTOR
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> mb_blockdev::Result<()> {
        mb_blockdev::check_request(self, lba, buf.len())?;
        for (i, out) in buf.chunks_exact_mut(SECTOR as usize).enumerate() {
            let s = lba + i as u64;
            // Plain sectors are read below, in runs; past the image: zeros.
            match self.overlay.sectors.get(&s) {
                Some(data) => out.copy_from_slice(data),
                None => out.fill(0),
            }
        }
        // Plain sectors, in runs.
        let n = buf.len() as u64 / SECTOR;
        let mut i = 0;
        while i < n {
            let s = lba + i;
            if self.overlay.sectors.contains_key(&s) || s * SECTOR >= self.base_len {
                i += 1;
                continue;
            }
            let mut j = i;
            while j < n
                && !self.overlay.sectors.contains_key(&(lba + j))
                && (lba + j) * SECTOR < self.base_len
            {
                j += 1;
            }
            let (a, b) = ((i * SECTOR) as usize, (j * SECTOR) as usize);
            let end = (lba + j) * SECTOR;
            if end <= self.base_len {
                self.dev.read_at(s * SECTOR, &mut buf[a..b])?;
            } else {
                // The image's last, partial sector.
                let keep = (self.base_len - s * SECTOR) as usize;
                self.dev.read_at(s * SECTOR, &mut buf[a..a + keep])?;
            }
            i = j;
        }
        Ok(())
    }
    fn write_blocks(&mut self, _lba: u64, _buf: &[u8]) -> mb_blockdev::Result<()> {
        Err(mb_blockdev::Error::ReadOnly)
    }
    fn read_only(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_kernel_lines() {
        let grub = "menuentry \"Try\" {\n\tlinux\t/casper/vmlinuz  --- quiet splash\n\tinitrd\t/casper/initrd\n}\n";
        let p = patch_cfg(grub, "persistent").unwrap();
        assert!(p.contains("\tlinux\t/casper/vmlinuz  --- quiet splash persistent\n"));
        assert!(p.contains("\tinitrd\t/casper/initrd\n"));
        // Idempotent.
        assert_eq!(patch_cfg(&p, "persistent"), None);
        let sys = "LABEL live\r\n  KERNEL /live/vmlinuz\r\n  APPEND initrd=/live/initrd.img boot=live\r\n";
        let p = patch_cfg(sys, "persistence").unwrap();
        assert!(p.contains("  APPEND initrd=/live/initrd.img boot=live persistence\r\n"));
        // Not kernel lines.
        assert_eq!(patch_cfg("set linux_gfx_mode=keep\nlinux\n", "x"), None);
        assert_eq!(
            patch_cfg("linux /k a=1\n", "cow_label=mb-persist").unwrap(),
            "linux /k a=1 cow_label=mb-persist\n"
        );
    }

    #[test]
    fn patch_cfg_preserves_comments_and_continuations() {
        let with_comment = "  linux /casper/vmlinuz quiet # boot args\n";
        let p = patch_cfg(with_comment, "persistent").unwrap();
        assert_eq!(p, "  linux /casper/vmlinuz quiet persistent # boot args\n");
        let with_cont = "  linux /casper/vmlinuz \\\n    quiet\n";
        let p = patch_cfg(with_cont, "persistent").unwrap();
        assert_eq!(p, "  linux /casper/vmlinuz persistent \\\n    quiet\n");
    }
}
