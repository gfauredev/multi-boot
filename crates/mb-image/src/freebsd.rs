//! FreeBSD handoff: load options for its EFI loader.
//!
//! FreeBSD (and the systems built on it: OPNsense, GhostBSD...) finds its
//! root file system by label, e.g. `/dev/iso9660/15_2_RELEASE_AMD64_CD`,
//! which the partition window provides. But GEOM refuses a GPT whose
//! entries overlap ("GEOM_PART: integrity check failed"), as a window
//! inside the data partition does, unless the tunable
//! `kern.geom.part.check_integrity` is 0. FreeBSD's `loader.efi` puts every
//! `name=value` word of its load options into its environment, which the
//! kernel inherits: the boot menu starts it with [`LOADER_OPTIONS`].

/// Load options for a FreeBSD EFI loader started with a partition window.
pub const LOADER_OPTIONS: &str = "kern.geom.part.check_integrity=0";

/// Whether an EFI loader is FreeBSD's `loader.efi` (`\EFI\BOOT\BOOTX64.EFI`
/// on FreeBSD media): it prints `FreeBSD/amd64 EFI loader, Revision N`.
pub fn is_freebsd_efi_loader(image: &[u8]) -> bool {
    contains(image, b"FreeBSD/") && contains(image, b" EFI loader, Revision ")
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_freebsd_loader() {
        let mut img = alloc::vec![0u8; 4096];
        let banner = b"FreeBSD/amd64 EFI loader, Revision 3.0";
        img[1000..1000 + banner.len()].copy_from_slice(banner);
        assert!(is_freebsd_efi_loader(&img));
        assert!(!is_freebsd_efi_loader(&img[..1010]));
        assert!(!is_freebsd_efi_loader(b"GRUB EFI loader, Revision 2"));
        assert!(!is_freebsd_efi_loader(b""));
    }
}
