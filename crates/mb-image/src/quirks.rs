//! Boot quirks: kernel arguments that some images need before they can find
//! their own files on a multiboot drive. They are added like persistence's
//! argument, without changing the image: the virtual CD gets an
//! [`Overlay`] with patched copies of the boot configuration files.
use alloc::string::String;

use mb_blockdev::ReadAt;

use crate::persist::{Overlay, overlay_with};

/// An image that needs extra kernel arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quirk {
    /// Proxmox installers (VE, Backup Server, Mail Gateway). Their initrd's
    /// `/init` looks for the ISO on whole disks only
    /// (`/sys/block/{hd,sr,scd,sd,nvme}*`), never on a partition such as
    /// the partition window. The kernel first runs the initrd's shell
    /// (`rdinit=`), which widens that scan to every block device, partitions
    /// included (`/sys/class/block/*`), then starts `/init` as usual (it
    /// stays process 1). If a release changes that line, `sed` changes
    /// nothing and the boot fails as it would without the quirk.
    Proxmox,
}

/// The shell command for [`Quirk::Proxmox`]. The command line it travels
/// on sets its limits: GRUB passes an argument holding spaces in double
/// quotes but escapes `'`, `"` and `\` with a backslash, which the kernel
/// does not undo; the kernel takes a word holding `=` for an environment
/// variable and drops one holding `.` (an unused module parameter). So no
/// quotes, backslashes, `=` or `.`. No `PATH` is set yet: full paths.
const PROXMOX_SCRIPT: &str = "/bin/sed -i s:/sys/block/nvme:/sys/class/block/: /init; exec /init";

impl Quirk {
    pub fn name(self) -> &'static str {
        match self {
            Quirk::Proxmox => "Proxmox installer (looks for its ISO on whole disks only)",
        }
    }

    /// The arguments, as they appear in the patched GRUB configuration.
    pub fn kernel_args(self) -> String {
        match self {
            Quirk::Proxmox => alloc::format!("rdinit=/bin/sh -c '{PROXMOX_SCRIPT}'"),
        }
    }

    /// The boot configuration `text` with the arguments added, or `None`
    /// when nothing changes.
    pub fn patch(self, text: &str) -> Option<String> {
        match self {
            // First on the line: the kernel gives the init program the
            // words it does not know, in order, and `-c` with its script
            // must come before any other (`proxtui`, `proxdebug`).
            Quirk::Proxmox => patch_grub_front(text, &self.kernel_args()),
        }
    }
}

/// The quirk an image needs, if any (from its root directory).
pub fn detect(dev: &mut impl ReadAt, iso_len: u64) -> Result<Option<Quirk>, String> {
    let (mut cd_info, mut installer) = (false, false);
    mb_iso::dir::walk(dev, iso_len, |e| {
        if e.tree != 0 || e.is_dir || e.path.matches('/').count() != 1 {
            return;
        }
        let name = e.path[1..].to_ascii_lowercase();
        cd_info |= name == ".cd-info";
        installer |= name.ends_with("-installer.squashfs");
    })
    .map_err(|e| alloc::format!("{e}"))?;
    Ok((cd_info && installer).then_some(Quirk::Proxmox))
}

/// The quirk an image needs and its overlay, if any configuration file
/// was patched.
pub fn overlay(dev: &mut impl ReadAt, iso_len: u64) -> Result<Option<(Quirk, Overlay)>, String> {
    let Some(q) = detect(dev, iso_len)? else {
        return Ok(None);
    };
    let ov = overlay_with(dev, iso_len, |text| q.patch(text))?;
    Ok((!ov.patched.is_empty()).then_some((q, ov)))
}

/// Inserts `args` right after the kernel path of every GRUB `linux`,
/// `linuxefi` and `linux16` line whose kernel is on the image itself (a
/// path starting with `/`; entries that boot an installed system, such as
/// `(lvm/pve-root)/boot/...`, are left alone), unless already there.
/// `None` when nothing changes.
pub fn patch_grub_front(text: &str, args: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len() + 256);
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        let rest = line.trim_start();
        let indent = &line[..line.len() - rest.len()];
        let word_len = rest
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let word = rest[..word_len].to_ascii_lowercase();
        let after = &rest[word_len..];
        let path = after.trim_start();
        let gap = &after[..after.len() - path.len()];
        let path_len = path
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(path.len());
        if matches!(word.as_str(), "linux" | "linuxefi" | "linux16")
            && !gap.is_empty()
            && path.starts_with('/')
            && !line.contains(args)
        {
            out.push_str(indent);
            out.push_str(&rest[..word_len]);
            out.push_str(gap);
            out.push_str(&path[..path_len]);
            out.push(' ');
            out.push_str(args);
            out.push_str(&path[path_len..]);
            changed = true;
        } else {
            out.push_str(line);
        }
    }
    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    const ARGS: &str =
        "rdinit=/bin/sh -c '/bin/sed -i s:/sys/block/nvme:/sys/class/block/: /init; exec /init'";

    #[test]
    fn proxmox_args() {
        assert_eq!(Quirk::Proxmox.kernel_args(), ARGS);
        // Nothing the command line would mangle (see PROXMOX_SCRIPT).
        assert!(!PROXMOX_SCRIPT.contains(['\'', '"', '\\', '=', '.']));
    }

    #[test]
    fn inserts_after_the_kernel_path() {
        let cfg = "menuentry 'Install' {\n    linux\t/boot/linux26 ro quiet proxtui\n    initrd\t/boot/initrd.img\n}\n";
        let p = Quirk::Proxmox.patch(cfg).unwrap();
        assert_eq!(
            p,
            format!(
                "menuentry 'Install' {{\n    linux\t/boot/linux26 {ARGS} ro quiet proxtui\n    initrd\t/boot/initrd.img\n}}\n"
            )
        );
        // Idempotent.
        assert_eq!(Quirk::Proxmox.patch(&p), None);
        // A kernel line with no arguments, CRLF.
        assert_eq!(
            patch_grub_front("linux /k\r\n", "a b").unwrap(),
            "linux /k a b\r\n"
        );
    }

    #[test]
    fn leaves_other_lines_alone() {
        for cfg in [
            // An installed system's kernel (rescue boot).
            "  linux (lvm/pve-root)/boot/pve/vmlinuz ro root=/dev/mapper/pve-root\n",
            // Not kernel lines.
            "set linux_gfx_mode=keep\n",
            "linux\n",
            "initrd /boot/initrd.img\n",
            "  APPEND initrd=/live/initrd.img\n",
            "# linux /boot/linux26\n",
        ] {
            assert_eq!(patch_grub_front(cfg, ARGS), None, "{cfg:?}");
        }
    }

    /// An ISO 9660 directory record.
    fn record(extent: u32, size: u32, dir: bool, name: &[u8]) -> alloc::vec::Vec<u8> {
        let mut r = alloc::vec![0u8; 33 + name.len() + (1 - name.len() % 2)];
        r[0] = r.len() as u8;
        r[2..6].copy_from_slice(&extent.to_le_bytes());
        r[6..10].copy_from_slice(&extent.to_be_bytes());
        r[10..14].copy_from_slice(&size.to_le_bytes());
        r[14..18].copy_from_slice(&size.to_be_bytes());
        r[25] = if dir { 2 } else { 0 };
        r[32] = name.len() as u8;
        r[33..33 + name.len()].copy_from_slice(name);
        r
    }

    /// A small ISO whose root holds `files` (name, contents), from sector 21.
    fn iso(files: &[(&[u8], &[u8])]) -> mb_blockdev::RamDevice<alloc::vec::Vec<u8>> {
        let mut d = alloc::vec![0u8; 2048 * 32];
        let mut pvd = [0u8; 2048];
        pvd[0] = 1;
        pvd[1..6].copy_from_slice(b"CD001");
        pvd[6] = 1;
        pvd[80..84].copy_from_slice(&32u32.to_le_bytes());
        pvd[84..88].copy_from_slice(&32u32.to_be_bytes());
        pvd[128..130].copy_from_slice(&2048u16.to_le_bytes());
        let root = record(20, 2048, true, &[0]);
        pvd[156..156 + root.len()].copy_from_slice(&root);
        d[16 * 2048..17 * 2048].copy_from_slice(&pvd);
        d[17 * 2048] = 255;
        d[17 * 2048 + 1..17 * 2048 + 6].copy_from_slice(b"CD001");
        let mut dir = record(20, 2048, true, &[0]);
        dir.extend(record(20, 2048, true, &[1]));
        for (i, (name, data)) in files.iter().enumerate() {
            let lba = 21 + i;
            dir.extend(record(lba as u32, data.len() as u32, false, name));
            d[lba * 2048..lba * 2048 + data.len()].copy_from_slice(data);
        }
        d[20 * 2048..20 * 2048 + dir.len()].copy_from_slice(&dir);
        mb_blockdev::RamDevice::new(d, 2048)
    }

    const GRUB: &[u8] = b"menuentry 'Install' {\n  linux /boot/linux26 ro quiet\n}\n";

    #[test]
    fn proxmox_iso_gets_an_overlay() {
        let mut dev = iso(&[
            (b".CD-INFO;1", b"PRODUCT='pve'\n"),
            (b"PVE-INSTALLER.SQUASHFS;1", b"hsqs"),
            (b"GRUB.CFG;1", GRUB),
        ]);
        let len = 2048 * 32;
        assert_eq!(detect(&mut dev, len).unwrap(), Some(Quirk::Proxmox));
        let (q, ov) = overlay(&mut dev, len).unwrap().unwrap();
        assert_eq!(q, Quirk::Proxmox);
        assert_eq!(ov.patched, ["/grub.cfg"]);
        // The patched copy follows the image; its record points there.
        let copy = ov.sectors.get(&32).unwrap();
        let text = core::str::from_utf8(copy).unwrap().trim_end_matches('\0');
        assert_eq!(
            text,
            format!("menuentry 'Install' {{\n  linux /boot/linux26 {ARGS} ro quiet\n}}\n")
        );
    }

    #[test]
    fn other_isos_get_none() {
        // A squashfs installer without Proxmox's .cd-info, and the reverse.
        for files in [
            &[
                (&b"PVE-INSTALLER.SQUASHFS;1"[..], &b"hsqs"[..]),
                (b"GRUB.CFG;1", GRUB),
            ][..],
            &[(b".CD-INFO;1", b"x"), (b"GRUB.CFG;1", GRUB)],
        ] {
            let mut dev = iso(files);
            assert_eq!(detect(&mut dev, 2048 * 32).unwrap(), None);
            assert_eq!(overlay(&mut dev, 2048 * 32).unwrap(), None);
        }
        // Proxmox, but no kernel line to patch.
        let mut dev = iso(&[
            (b".CD-INFO;1", b"x"),
            (b"PVE-INSTALLER.SQUASHFS;1", b"hsqs"),
            (b"GRUB.CFG;1", b"set timeout=5\n"),
        ]);
        assert_eq!(overlay(&mut dev, 2048 * 32).unwrap(), None);
    }
}
