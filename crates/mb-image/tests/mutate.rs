//! Damaged drives must not panic what the boot menus run on them: the
//! partition table, the data file system, the scan, each image's facts and
//! plan, disk-image windows and the persistence and quirk overlays. Two drives (exFAT
//! and FAT32 data partitions, holding an El Torito ISO with a casper
//! layout, a disk image, an EFI file and a configuration) get random bytes
//! changed in the GPT, the file system metadata, the ISO and the backup
//! GPT. More cases: `MB_MUTATE_CASES=100000 cargo test -p mb-image --test
//! mutate --release` (keep overflow checks: `--config
//! profile.release.overflow-checks=true`).
use std::collections::BTreeMap;
use std::sync::OnceLock;

use mb_blockdev::{BlockDevice, ExtentMap, RamDevice, Slice};
use mb_gpt::{Gpt, Guid, Partition, Table};
use proptest::prelude::*;

const DISK_MIB: u64 = 80;
const DATA_MIB: u64 = 70;

/// The base image with some bytes changed (read-only, as the menus mostly
/// are; writes are refused).
struct Patched<'a> {
    base: &'a [u8],
    patch: &'a BTreeMap<usize, u8>,
}

impl BlockDevice for Patched<'_> {
    fn block_size(&self) -> u32 {
        512
    }
    fn num_blocks(&self) -> u64 {
        self.base.len() as u64 / 512
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> mb_blockdev::Result<()> {
        mb_blockdev::check_request(self, lba, buf.len())?;
        let o = lba as usize * 512;
        buf.copy_from_slice(&self.base[o..o + buf.len()]);
        for (&k, &v) in self.patch.range(o..o + buf.len()) {
            buf[k - o] = v;
        }
        Ok(())
    }
    fn write_blocks(&mut self, _: u64, _: &[u8]) -> mb_blockdev::Result<()> {
        Err(mb_blockdev::Error::ReadOnly)
    }
    fn read_only(&self) -> bool {
        true
    }
}

/// An ISO 9660 directory record.
fn record(extent: u32, size: u32, dir: bool, name: &[u8]) -> Vec<u8> {
    let mut r = vec![0u8; 33 + name.len() + (1 - name.len() % 2)];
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

/// A small El Torito ISO (BIOS and UEFI entries) with `/casper` and a GRUB
/// configuration, so that persistence applies.
fn iso() -> Vec<u8> {
    let mut d = vec![0u8; 2048 * 64];
    let put = |d: &mut Vec<u8>, lba: usize, s: &[u8]| {
        d[lba * 2048..lba * 2048 + s.len()].copy_from_slice(s)
    };
    let mut s = [0u8; 2048];
    s[0] = 1;
    s[1..6].copy_from_slice(b"CD001");
    s[6] = 1;
    s[40..72].fill(b' ');
    s[40..44].copy_from_slice(b"TEST");
    s[80..84].copy_from_slice(&64u32.to_le_bytes());
    s[128..130].copy_from_slice(&2048u16.to_le_bytes());
    let root = record(30, 2048, true, &[0]);
    s[156..156 + root.len()].copy_from_slice(&root);
    put(&mut d, 16, &s);
    // Boot record, terminator, boot catalog.
    s = [0u8; 2048];
    s[1..6].copy_from_slice(b"CD001");
    s[6] = 1;
    s[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
    s[71..75].copy_from_slice(&20u32.to_le_bytes());
    put(&mut d, 17, &s);
    s = [0u8; 2048];
    s[0] = 255;
    s[1..6].copy_from_slice(b"CD001");
    put(&mut d, 18, &s);
    s = [0u8; 2048];
    s[0] = 1;
    s[30] = 0x55;
    s[31] = 0xAA;
    let sum = s[..32].chunks_exact(2).fold(0u16, |a, c| {
        a.wrapping_add(u16::from_le_bytes([c[0], c[1]]))
    });
    s[28..30].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
    s[32] = 0x88;
    s[38..40].copy_from_slice(&4u16.to_le_bytes());
    s[40..44].copy_from_slice(&40u32.to_le_bytes());
    s[64] = 0x91;
    s[65] = 0xEF;
    s[66..68].copy_from_slice(&1u16.to_le_bytes());
    s[96] = 0x88;
    s[102..104].copy_from_slice(&1u16.to_le_bytes());
    s[104..108].copy_from_slice(&40u32.to_le_bytes());
    put(&mut d, 20, &s);
    // The EFI boot image: a tiny FAT.
    s = [0u8; 2048];
    s[11..13].copy_from_slice(&512u16.to_le_bytes());
    s[13] = 1;
    s[19..21].copy_from_slice(&16u16.to_le_bytes());
    s[510] = 0x55;
    s[511] = 0xAA;
    put(&mut d, 40, &s);
    let mut dir = Vec::new();
    dir.extend(record(30, 2048, true, &[0]));
    dir.extend(record(30, 2048, true, &[1]));
    dir.extend(record(31, 2048, true, b"CASPER"));
    dir.extend(record(50, 21, false, b"BOOT.CFG;1"));
    put(&mut d, 30, &dir);
    let mut dir = Vec::new();
    dir.extend(record(31, 2048, true, &[0]));
    dir.extend(record(30, 2048, true, &[1]));
    dir.extend(record(50, 21, false, b"GRUB.CFG;1"));
    put(&mut d, 31, &dir);
    put(&mut d, 50, b"linux /vmlinuz quiet\n");
    d
}

fn drive(fat: bool) -> Vec<u8> {
    let blocks = DISK_MIB * 2048;
    let mut dev = RamDevice::zeroed(512, blocks);
    let mut g = Gpt::new(Guid::from_random([1; 16]), 512, blocks);
    g.add(Partition {
        type_guid: Guid::BASIC_DATA,
        unique_guid: Guid::from_random([2; 16]),
        first_lba: 2048,
        last_lba: 2048 + DATA_MIB * 2048 - 1,
        attributes: 0,
        name: "MBDATA".into(),
    })
    .unwrap();
    g.write(&mut dev, true).unwrap();
    {
        let mut part = Slice::new(&mut dev, 2048, DATA_MIB * 2048).unwrap();
        if fat {
            let opts = mb_fat::FormatOptions {
                cluster_size: Some(512),
                label: "MBDATA".into(),
                ..Default::default()
            };
            mb_fat::format(&mut part, &opts).unwrap();
        } else {
            let opts = mb_exfat::FormatOptions {
                cluster_size: Some(4096),
                ..Default::default()
            };
            mb_exfat::format(&mut part, &opts).unwrap();
        }
        let mut fs = mb_fs::DataFs::open(part).unwrap();
        let mut d = fs.mkdir_all("/isos").unwrap();
        fs.write_file(&mut d, "a.iso", &iso()).unwrap();
        fs.write_file(&mut d, "b.img", &iso()[..2048 * 8]).unwrap();
        let mut root = fs.root();
        fs.write_file(&mut root, "x.efi", b"MZ\0\0").unwrap();
        let mut m = fs.mkdir_all("/multiboot").unwrap();
        let cfg = br#"{"default":"/isos/a.iso","images":[{"path":"/isos/a.iso","persistence":"/p.dat"}]}"#;
        fs.write_file(&mut m, "config.json", cfg).unwrap();
        fs.sync().unwrap();
    }
    dev.into_inner()
}

/// What the menus do with a drive, up to the boot.
fn menu_pipeline(dev: &mut impl BlockDevice) {
    let Ok(t) = Table::read(dev) else { return };
    let _ = (t.parts(), t.esp(), t.free_entries());
    for p in t.data_candidates() {
        let Ok(part) = Slice::new(&mut *dev, p.first_lba, p.blocks) else {
            continue;
        };
        let Ok(mut fs) = mb_fs::DataFs::open(part) else {
            continue;
        };
        let cfg = fs
            .lookup(mb_config::CONFIG_PATH)
            .and_then(|n| fs.read_to_vec(&n))
            .ok()
            .and_then(|b| mb_config::Config::from_json(&b).ok())
            .unwrap_or_default();
        let env = mb_image::EnvFacts {
            disk_block_size: 512,
            disk_writable: true,
            free_ram: Some(1 << 33),
            ram_disk_protocol: true,
            acpi_table_protocol: true,
            efi_machine: Some(mb_image::content::MACHINE_X64),
            free_table_entries: Some(100),
        };
        for f in mb_image::scan::scan(&mut fs, &cfg) {
            let facts = mb_image::scan::facts(&mut fs, &f, p.first_lba * 512);
            let _ = facts.label();
            if let Ok(plan) = mb_image::plan(&facts, &env, &cfg) {
                let _ = plan.to_string();
            }
            if let Some(d) = facts.disk() {
                let _ = mb_image::disk_windows(d, 1 << 20, facts.size, 512, 1);
            }
            if let Ok(ext) = fs.extents(&f.node)
                && let Ok(mut m) = ExtentMap::new(fs.device(), ext, f.node.data_length, 2048)
            {
                let file = Ok((1 << 24, 16 << 20));
                let _ = mb_image::persist::prepare("/p.dat", file, &mut m, f.node.data_length);
                let _ = mb_image::quirks::overlay(&mut m, f.node.data_length);
            }
            let _ = fs.read(&f.node, 0, &mut [0u8; 4096]);
        }
        let _ = (fs.min_size(), fs.largest_free_run(), fs.free_clusters());
        break;
    }
}

struct Base {
    image: Vec<u8>,
    /// (start, length) of the areas mutated: GPT, file system metadata,
    /// the ISO, the backup GPT.
    regions: [(usize, usize); 4],
}

fn bases() -> &'static [Base; 2] {
    static B: OnceLock<[Base; 2]> = OnceLock::new();
    B.get_or_init(|| {
        [false, true].map(|fat| {
            let image = drive(fat);
            let mut dev = RamDevice::new(image.clone(), 512);
            let part = Slice::new(&mut dev, 2048, DATA_MIB * 2048).unwrap();
            let mut fs = mb_fs::DataFs::open(part).unwrap();
            let n = fs.lookup("/isos/a.iso").unwrap();
            let iso_at = 2048 * 512 + fs.extents(&n).unwrap()[0].disk_offset as usize;
            let len = image.len();
            Base {
                image,
                regions: [
                    (0, 64 * 512),
                    (1 << 20, 3 << 20),
                    (iso_at, 2048 * 64),
                    (len - 64 * 512, 64 * 512),
                ],
            }
        })
    })
}

fn cases() -> u32 {
    std::env::var("MB_MUTATE_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(200)
}

#[test]
fn intact_drives_list_their_images() {
    for b in bases() {
        let mut dev = Patched {
            base: &b.image,
            patch: &BTreeMap::new(),
        };
        let t = Table::read(&mut dev).unwrap();
        let p = t.data_candidates().remove(0);
        let part = Slice::new(&mut dev, p.first_lba, p.blocks).unwrap();
        let mut fs = mb_fs::DataFs::open(part).unwrap();
        let found = mb_image::scan::scan(&mut fs, &Default::default());
        assert_eq!(found.len(), 3);
        menu_pipeline(&mut dev);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn damaged_drives_do_not_panic(
        which in 0usize..2,
        changes in prop::collection::vec((0usize..4, any::<u32>(), 0u8..4, any::<u8>()), 1..16),
    ) {
        let b = &bases()[which];
        let mut patch = BTreeMap::new();
        for (region, at, kind, v) in changes {
            let (start, len) = b.regions[region];
            let pos = start + at as usize % len;
            let byte = match kind {
                0 => 0,
                1 => 0xFF,
                2 => b.image[pos] ^ (1 << (v % 8)),
                _ => v,
            };
            patch.insert(pos, byte);
        }
        menu_pipeline(&mut Patched { base: &b.image, patch: &patch });
    }
}
