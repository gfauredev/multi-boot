use super::*;
use alloc::collections::BTreeMap;
use alloc::format;
use mb_blockdev::RamDevice;
use proptest::prelude::*;

fn fresh(mib: u64, cluster: Option<u32>) -> Fat32<RamDevice> {
    let mut dev = RamDevice::zeroed(512, mib * 2048);
    format(
        &mut dev,
        &FormatOptions {
            cluster_size: cluster,
            label: "MBDATA".into(),
            ..Default::default()
        },
    )
    .unwrap();
    Fat32::open(dev).unwrap()
}

#[test]
fn format_and_mount() {
    let mut fs = fresh(64, Some(512));
    assert_eq!(fs.label(), "MBDATA");
    assert_eq!(fs.cluster_size(), 512);
    assert_eq!(fs.free_clusters().unwrap(), fs.cluster_count() - 1);
    assert!(fs.read_dir(&fs.root()).unwrap().is_empty());
    // Too small for FAT32 with 4 KiB clusters.
    let mut dev = RamDevice::zeroed(512, 64 * 2048);
    assert!(
        format(
            &mut dev,
            &FormatOptions {
                cluster_size: Some(4096),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert_eq!(
        Fat32::open(RamDevice::zeroed(512, 2048)).err(),
        Some(Error::NotFat32)
    );
}

#[test]
fn data_area_aligned() {
    // 261 MiB used to put the data area at sector 1076: clusters (and
    // persistence files) not 4 KiB aligned.
    for (mib, cluster) in [
        (64, None),
        (100, None),
        (261, None),
        (300, Some(4096)),
        (1000, None),
    ] {
        let mut fs = fresh(mib, cluster);
        let start = fs.bpb().data_start() * 512;
        assert_eq!(start % (1 << 20), 0, "{mib} MiB: data at byte {start}");
        let b = fs.bpb().clone();
        assert!(u64::from(b.fat_sectors) * 512 / 4 >= u64::from(b.cluster_count()) + 2);
        let mut root = fs.root();
        let n = fs.write_file(&mut root, "a.bin", &[7u8; 5000]).unwrap();
        let at = fs.extents(&n).unwrap()[0].disk_offset;
        assert_eq!(
            at % fs.cluster_size().min(4096),
            0,
            "{mib} MiB: file at byte {at}"
        );
        let fs = Fat32::open(fs.into_device()).unwrap();
        assert_eq!(fs.label(), "MBDATA");
    }
}

#[test]
fn names() {
    assert_eq!(as_short_name("README.TXT").unwrap().1, 0);
    assert_eq!(as_short_name("readme.txt").unwrap().1, 0x18);
    assert!(as_short_name("ReadMe.txt").is_none());
    assert!(as_short_name("a.b.c").is_none());
    assert!(as_short_name("toolongname.iso").is_none());
    let a = short_alias("ubuntu-26.04.1-desktop-amd64.iso", &[]);
    assert_eq!(&a, b"UBUNTU~1ISO");
    let b = short_alias("ubuntu-26.04.1-desktop-amd64.iso", &[a]);
    assert_eq!(&b, b"UBUNTU~2ISO");
    assert_eq!(&short_alias(".hidden", &[]), b"HIDDEN~1   ");
    assert!(!names_equal("Grüße.ISO", "GRÜSSE.iso"));
    assert!(names_equal("Été.iso", "éTÉ.ISO"));
    assert!(!valid_long_name("a:b"));
    assert!(!valid_long_name("trailing."));
}

#[test]
fn create_read_remove() {
    let mut fs = fresh(264, Some(4096));
    let mut root = fs.root();
    let data: Vec<u8> = (0..100_000u32).map(|i| (i % 253) as u8).collect();
    let f = fs.write_file(&mut root, "Test Image.iso", &data).unwrap();
    let ext = fs.extents(&f).unwrap();
    assert_eq!(ext.len(), 1);
    assert_eq!(ext[0].len, data.len() as u64);
    let again = fs.lookup("/test image.ISO").unwrap();
    assert_eq!(again.name, "Test Image.iso");
    assert_eq!(fs.read_to_vec(&again).unwrap(), data);
    assert_eq!(
        fs.write_file(&mut root, "TEST IMAGE.iso", b"x").err(),
        Some(Error::Exists)
    );
    let alias = fs.write_file(&mut root, "config.json", b"{}").unwrap();
    assert_eq!(&alias.short_name, b"CONFIG~1JSO");
    assert_eq!(fs.lookup("CONFIG.JSON").unwrap().name, "config.json");
    let short = fs.write_file(&mut root, "readme.txt", b"hi").unwrap();
    assert_eq!(&short.short_name, b"README  TXT");
    assert_eq!(fs.lookup("README.TXT").unwrap().name, "readme.txt");
    let free_before = fs.free_clusters().unwrap();
    fs.remove(&again).unwrap();
    assert_eq!(fs.free_clusters().unwrap(), free_before + 25);
    assert_eq!(fs.lookup("Test Image.iso").err(), Some(Error::NotFound));
    fs.sync().unwrap();
    assert_eq!(
        fs.create_contiguous(&mut root, "big.iso", 1 << 32).err(),
        Some(Error::TooLarge)
    );
}

#[test]
fn directories_grow() {
    let mut fs = fresh(64, Some(512));
    let mut d = fs.mkdir_all("/a/b").unwrap();
    // 512-byte clusters hold 16 slots; each name takes 2 or 3.
    for i in 0..100 {
        fs.write_file(&mut d, &format!("file-{i:03}.bin"), &[i as u8; 10])
            .unwrap();
    }
    assert_eq!(fs.read_dir(&d).unwrap().len(), 100);
    let f = fs.lookup("/A/B/FILE-099.BIN").unwrap();
    assert_eq!(fs.read_to_vec(&f).unwrap(), [99u8; 10]);
    let mut root = fs.root();
    for i in 0..60 {
        fs.write_file(
            &mut root,
            &format!("a rather long root file name {i}.txt"),
            b"r",
        )
        .unwrap();
    }
    assert_eq!(fs.read_dir(&fs.root()).unwrap().len(), 61);
    // Removing a directory needs it empty.
    assert!(fs.remove(&d).is_err());
    assert_eq!(fs.lookup("a/b/..").err(), Some(Error::NotFound));
    let free = fs.free_clusters().unwrap();
    let fs2 = &mut fs;
    fs2.sync().unwrap();
    let dev = fs.into_device();
    let mut fs = Fat32::open(dev).unwrap();
    assert_eq!(fs.free_clusters().unwrap(), free);
    assert_eq!(fs.lookup("a/b/file-042.bin").unwrap().data_length, 10);
}

#[derive(Debug, Clone)]
enum Op {
    Write(u8, u16),
    Remove(u8),
    Remount,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0u8..24, 0u16..5000).prop_map(|(n, s)| Op::Write(n, s)),
        2 => (0u8..24).prop_map(Op::Remove),
        1 => Just(Op::Remount),
    ]
}

fn name(n: u8) -> String {
    match n % 3 {
        0 => format!("F{n}.BIN"),
        1 => format!("long file name number {n}.iso"),
        _ => format!("sub/dir/Nested {n}.img"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    /// Writes, removals and remounts against an in-memory model: contents
    /// read back, no cluster leaks (free count = total − used).
    #[test]
    fn model(ops in proptest::collection::vec(op(), 1..40)) {
        let mut fs = fresh(64, Some(512));
        let total = fs.free_clusters().unwrap();
        let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut dirs = 0u32;
        for o in ops {
            match o {
                Op::Write(n, size) => {
                    let path = name(n);
                    if model.contains_key(&path) {
                        continue;
                    }
                    let (dir, file) = path.rsplit_once('/').unwrap_or(("", &path));
                    if !dir.is_empty() && fs.lookup(dir).is_err() {
                        dirs += 2;
                    }
                    let mut d = fs.mkdir_all(dir).unwrap();
                    let data: Vec<u8> = (0..size).map(|i| (i as u8) ^ n).collect();
                    fs.write_file(&mut d, file, &data).unwrap();
                    model.insert(path, data);
                }
                Op::Remove(n) => {
                    let path = name(n);
                    if model.remove(&path).is_some() {
                        let node = fs.lookup(&path).unwrap();
                        fs.remove(&node).unwrap();
                    }
                }
                Op::Remount => {
                    fs.sync().unwrap();
                    fs = Fat32::open(fs.into_device()).unwrap();
                }
            }
        }
        for (p, d) in &model {
            let n = fs.lookup(p).unwrap();
            prop_assert_eq!(&fs.read_to_vec(&n).unwrap(), d);
            prop_assert_eq!(fs.extents(&n).unwrap().len(), usize::from(!d.is_empty()));
        }
        let used: u32 = model.values().map(|d| d.len().div_ceil(512) as u32).sum();
        let used_dirs: u32 = if dirs > 0 {
            let a = fs.lookup("sub").unwrap();
            let b = fs.lookup("sub/dir").unwrap();
            (fs.runs(&a).unwrap().iter().map(|r| r.count).sum::<u32>())
                + fs.runs(&b).unwrap().iter().map(|r| r.count).sum::<u32>()
        } else { 0 };
        let root: u32 = fs.runs(&fs.root()).unwrap().iter().map(|r| r.count).sum::<u32>() - 1;
        prop_assert_eq!(fs.free_clusters().unwrap(), total - used - used_dirs - root);
        // The count FSInfo will carry matches a full rescan.
        fs.sync().unwrap();
        let mut again = Fat32::open(fs.into_device()).unwrap();
        prop_assert_eq!(again.free_clusters().unwrap(), total - used - used_dirs - root);
    }
}

#[test]
fn shrink_keeps_files() {
    let mut fs = fresh(64, Some(512));
    let mut root = fs.root();
    let data: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    fs.write_file(&mut root, "keep.bin", &data).unwrap();
    fs.sync().unwrap();
    let min = fs.min_size().unwrap();
    // At least the 65525 clusters of FAT32.
    assert!(min >= 65_525 * 512, "{min}");
    let new = fs.shrink(48 << 20).unwrap();
    assert!(new <= 48 << 20 && new > (48 << 20) - 1024, "{new}");
    let dev = fs.into_device();
    let mut fs = Fat32::open(dev).unwrap();
    assert_eq!(fs.bpb().total_sectors * 512, new);
    let n = fs.lookup("/keep.bin").unwrap();
    assert_eq!(fs.read_to_vec(&n).unwrap(), data);
    assert!(fs.shrink(min - 512).is_err());
    let mut root = fs.root();
    fs.write_file(&mut root, "more.bin", &data).unwrap();
    fs.sync().unwrap();
    let free = fs.free_clusters().unwrap();
    assert!(free < fs.cluster_count());
}

#[test]
fn clean_bit_while_writing() {
    let mut fs = fresh(64, Some(512));
    let clean = |fs: &mut Fat32<RamDevice>| {
        let mut b = [0u8; 4];
        let at = fs.fat_base(0) + 4;
        fs.device().read_at(at, &mut b).unwrap();
        u32::from_le_bytes(b) & CLEAN != 0
    };
    assert!(clean(&mut fs) && !fs.was_dirty());
    let mut root = fs.root();
    fs.write_file(&mut root, "a.txt", b"hello").unwrap();
    assert!(!clean(&mut fs), "cleared on disk before the first change");
    fs.sync().unwrap();
    assert!(clean(&mut fs));
    // A volume dirty at mount stays dirty after writes and sync.
    let n = fs.lookup("/a.txt").unwrap();
    fs.remove(&n).unwrap();
    let dev = fs.into_device();
    let mut fs = Fat32::open(dev).unwrap();
    assert!(fs.was_dirty());
    let mut root = fs.root();
    fs.write_file(&mut root, "b.txt", b"x").unwrap();
    fs.sync().unwrap();
    assert!(!clean(&mut fs));
    assert!(fs.shrink(u64::MAX).is_err());
}

#[test]
fn contiguous_aligned() {
    let mut fs = fresh(64, Some(512));
    let mut root = fs.root();
    for phase in [0u64, 512, 1536] {
        // A one-byte file first, so the next free cluster is rarely aligned.
        fs.write_file(&mut root, &format!("pad{phase}"), b"x")
            .unwrap();
        let f = fs
            .create_contiguous_aligned(&mut root, &format!("f{phase}"), 3 * 4096, phase, 4096)
            .unwrap();
        let ext = fs.extents(&f).unwrap();
        assert_eq!(ext.len(), 1);
        assert_eq!((phase + ext[0].disk_offset) % 4096, 0, "phase {phase}");
    }
}

#[test]
fn entries_written_after_their_clusters() {
    // Before any sync, the FAT on disk already allocates what a new
    // directory entry points to (a power cut must never leave an entry
    // pointing to a free cluster).
    let mut fs = fresh(64, Some(512));
    let mut root = fs.root();
    let d = fs.mkdir(&mut root, "persistence").unwrap();
    let f = fs.write_file(&mut root, "big.bin", &[7u8; 5000]).unwrap();
    for c in [d.first_cluster, f.first_cluster] {
        for copy in 0..fs.bpb.fats {
            let at = fs.fat_base(copy) + u64::from(c) * 4;
            let mut e = [0u8; 4];
            fs.device().read_at(at, &mut e).unwrap();
            assert_ne!(u32::from_le_bytes(e) & MASK, 0, "cluster {c}, FAT {copy}");
        }
    }
}
