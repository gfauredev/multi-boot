use super::*;
use mb_blockdev::{BlockDevice, RamDevice};

/// Builds a minimal ISO: PVD, El Torito boot record, terminator, catalog
/// with an x86 default entry and an EFI section whose sector count is 1
/// while the FAT image is 1.44 MB.
fn sample(hybrid_gpt: bool) -> RamDevice {
    let mut d = RamDevice::zeroed(2048, 1200);
    let mut s = [0u8; 2048];
    // PVD
    s[0] = 1;
    s[1..6].copy_from_slice(b"CD001");
    s[6] = 1;
    s[40..72].fill(b' ');
    s[40..49].copy_from_slice(b"TEST_2026");
    s[80..84].copy_from_slice(&1200u32.to_le_bytes());
    s[128..130].copy_from_slice(&2048u16.to_le_bytes());
    d.write_blocks(16, &s).unwrap();
    // Boot record
    s = [0u8; 2048];
    s[1..6].copy_from_slice(b"CD001");
    s[6] = 1;
    s[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
    s[71..75].copy_from_slice(&20u32.to_le_bytes());
    d.write_blocks(17, &s).unwrap();
    // Terminator
    s = [0u8; 2048];
    s[0] = 255;
    s[1..6].copy_from_slice(b"CD001");
    d.write_blocks(18, &s).unwrap();
    // Catalog
    s = [0u8; 2048];
    s[0] = 1;
    s[30] = 0x55;
    s[31] = 0xAA;
    let sum = s[..32].chunks_exact(2).fold(0u16, |a, c| {
        a.wrapping_add(u16::from_le_bytes([c[0], c[1]]))
    });
    s[28..30].copy_from_slice(&(0u16.wrapping_sub(sum)).to_le_bytes());
    s[32] = 0x88;
    s[38..40].copy_from_slice(&4u16.to_le_bytes());
    s[40..44].copy_from_slice(&30u32.to_le_bytes());
    s[64] = 0x91;
    s[65] = 0xEF;
    s[66..68].copy_from_slice(&1u16.to_le_bytes());
    s[96] = 0x88;
    s[102..104].copy_from_slice(&1u16.to_le_bytes());
    s[104..108].copy_from_slice(&40u32.to_le_bytes());
    d.write_blocks(20, &s).unwrap();
    // FAT12 BPB at sector 40: 2880 sectors of 512 bytes.
    s = [0u8; 2048];
    s[11..13].copy_from_slice(&512u16.to_le_bytes());
    s[13] = 1;
    s[19..21].copy_from_slice(&2880u16.to_le_bytes());
    s[510] = 0x55;
    s[511] = 0xAA;
    d.write_blocks(40, &s).unwrap();
    if hybrid_gpt {
        let mut m = [0u8; 2048];
        m[510] = 0x55;
        m[511] = 0xAA;
        m[446 + 4] = 0xEE;
        m[512..520].copy_from_slice(b"EFI PART");
        m[512 + 72..512 + 80].copy_from_slice(&2u64.to_le_bytes());
        m[512 + 80..512 + 84].copy_from_slice(&4u32.to_le_bytes());
        m[512 + 84..512 + 88].copy_from_slice(&128u32.to_le_bytes());
        m[1024..1040].copy_from_slice(&[
            0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E,
            0xC9, 0x3B,
        ]);
        d.write_blocks(0, &m).unwrap();
    }
    d
}

#[test]
fn probe_el_torito() {
    let mut d = sample(false);
    let len = d.size();
    let info = probe(&mut d, len).unwrap();
    assert_eq!(info.label, "TEST_2026");
    assert_eq!(info.volume_size, 1200 * 2048);
    assert_eq!(info.boot_entries.len(), 2);
    let efi: Vec<_> = info.efi_entries().collect();
    assert_eq!(efi.len(), 1);
    assert_eq!(efi[0].load_rba, 40);
    assert_eq!(
        efi[0].image_len,
        2880 * 512,
        "BPB size wins over sector count 1"
    );
    assert_eq!(info.boot_entries[0].image_len, 4 * 512);
    assert!(info.uefi_bootable());
    assert!(!info.hybrid.gpt);
}

/// OPNsense's ISOs tag their EFI image (a FAT file system) x86, in the
/// default entry's platform: it is still an EFI entry, and not BIOS boot
/// code; the other x86 entry stays the BIOS one.
#[test]
fn fat_image_tagged_x86_is_efi() {
    let mut d = sample(false);
    let mut cat = [0u8; 2048];
    d.read_blocks(20, &mut cat).unwrap();
    cat[65] = platform::X86;
    d.write_blocks(20, &cat).unwrap();
    let len = d.size();
    let info = probe(&mut d, len).unwrap();
    assert!(
        info.boot_entries
            .iter()
            .all(|e| e.platform == platform::X86)
    );
    let efi: Vec<_> = info.efi_entries().collect();
    assert_eq!(efi.len(), 1);
    assert_eq!(efi[0].load_rba, 40);
    assert!(info.uefi_bootable());
    let bios: Vec<_> = info
        .boot_entries
        .iter()
        .filter(|e| e.is_bios_no_emulation())
        .collect();
    assert_eq!(bios.len(), 1);
    assert_eq!(bios[0].load_rba, 30);
}

#[test]
fn probe_hybrid_gpt() {
    let mut d = sample(true);
    let len = d.size();
    let info = probe(&mut d, len).unwrap();
    assert!(info.hybrid.gpt && info.hybrid.has_esp);
}

#[test]
fn not_iso() {
    let mut d = RamDevice::zeroed(2048, 64);
    assert_eq!(probe(&mut d, 64 * 2048), Err(Error::NotIso));
}

/// A directory record of `len` bytes for `name`.
fn record(extent: u32, size: u32, dir: bool, name: &[u8], len: usize) -> Vec<u8> {
    let mut r = vec![0u8; len];
    r[0] = len as u8;
    r[2..6].copy_from_slice(&extent.to_le_bytes());
    r[10..14].copy_from_slice(&size.to_le_bytes());
    r[25] = if dir { 2 } else { 0 };
    r[32] = name.len() as u8;
    r[33..33 + name.len()].copy_from_slice(name);
    r
}

/// `sample` with a two-sector root directory at sector 50 holding one file
/// record that starts at byte `at` of the directory (preceded by padding
/// records in the first sector).
fn with_root(at: usize) -> RamDevice {
    let mut d = sample(false);
    let mut root = vec![0u8; 4096];
    root[..34].copy_from_slice(&record(50, 4096, true, &[0], 34));
    root[34..68].copy_from_slice(&record(50, 4096, true, &[1], 34));
    // Records up to `at` when it is in the first sector.
    let mut pos = 68;
    while at < 2048 && pos < at {
        let n = (at - pos).min(200);
        root[pos..pos + n].copy_from_slice(&record(60, 0, false, b"PAD;1", n));
        pos += n;
    }
    let r = record(60, 10, false, b"BOOT.CFG;1", 60);
    root[at..at + r.len()].copy_from_slice(&r);
    d.write_at(50 * 2048, &root).unwrap();
    d.write_at(16 * 2048 + 156, &record(50, 4096, true, &[0], 34))
        .unwrap();
    d
}

#[test]
fn walk_records() {
    let paths = |mut d: RamDevice| {
        let len = d.size();
        let mut v = Vec::new();
        dir::walk(&mut d, len, |e| v.push((e.path.clone(), e.record_at))).map(|()| v)
    };
    // In the second sector, after a zero-length (padding) byte.
    assert_eq!(
        paths(with_root(2048)),
        Ok(vec![(String::from("/boot.cfg"), 50 * 2048 + 2048)])
    );
    // Across the sector boundary: rejected (records are rewritten in
    // place, one sector at a time).
    assert_eq!(
        paths(with_root(2020)),
        Err(Error::Invalid("directory record"))
    );
}

mod props {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// A damaged ISO (random bytes over the descriptors, catalog and
        /// boot image) gives an error or facts, never a panic, and the
        /// facts stay within the image.
        #[test]
        fn corrupted_iso_never_panics(
            hybrid in any::<bool>(),
            edits in proptest::collection::vec((16u64 * 2048..48 * 2048, any::<u8>()), 1..64),
            len in 0u64..1200 * 2048,
        ) {
            let mut d = sample(hybrid);
            for (off, b) in edits {
                d.write_at(off, &[b]).unwrap();
            }
            if let Ok(info) = probe(&mut d, len) {
                for e in &info.boot_entries {
                    let _ = e.byte_offset();
                    let _ = e.is_bios_no_emulation();
                }
            }
        }

        /// Random bytes where the volume descriptors are.
        #[test]
        fn random_descriptors_never_panic(
            bytes in proptest::collection::vec(any::<u8>(), 2048 * 4),
        ) {
            let mut d = RamDevice::zeroed(2048, 64);
            d.write_at(16 * 2048, &bytes).unwrap();
            let _ = probe(&mut d, 64 * 2048);
        }
    }
}

#[test]
fn bios_floppy_geometry() {
    let e = |platform, bootable, media_type| BootEntry {
        platform,
        bootable,
        media_type,
        load_segment: 0,
        sector_count: 1,
        load_rba: 144,
        image_len: 512,
        fat: true,
    };
    assert_eq!(e(platform::X86, true, 1).bios_floppy(), Some((2, 15, 2400)));
    assert_eq!(e(platform::X86, true, 2).bios_floppy(), Some((2, 18, 2880)));
    assert_eq!(e(platform::X86, true, 3).bios_floppy(), Some((2, 36, 5760)));
    assert_eq!(e(platform::X86, true, 0).bios_floppy(), None);
    assert_eq!(e(platform::X86, true, 4).bios_floppy(), None);
    assert_eq!(e(platform::X86, false, 2).bios_floppy(), None);
    assert_eq!(e(platform::EFI, true, 2).bios_floppy(), None);
    // A floppy image is no EFI image, even a FAT one.
    assert!(!e(platform::X86, true, 2).is_efi());
}
