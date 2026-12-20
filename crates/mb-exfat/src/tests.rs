use super::*;
use alloc::format;
use alloc::string::ToString;
use mb_blockdev::RamDevice;

fn fresh(mib: u64, cluster: Option<u32>) -> ExFat<RamDevice> {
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
    ExFat::open(dev).unwrap()
}

#[test]
fn format_and_mount() {
    let fs = fresh(64, None);
    assert_eq!(fs.label(), "MBDATA");
    assert_eq!(fs.cluster_size(), 4096);
    // Cluster heap is 64 KiB aligned for small volumes.
    assert_eq!(
        (u64::from(fs.boot_sector().cluster_heap_offset) * 512) % 65536,
        0
    );
}

#[test]
fn upcase_roundtrip() {
    let map = upcase::generate();
    assert_eq!(map[b'a' as usize], b'A' as u16);
    assert_eq!(map[0xE9], 0xC9);
    assert_eq!(upcase::decompress(&upcase::compress(&map)), map);
}

#[test]
fn create_read_remove() {
    let mut fs = fresh(32, Some(4096));
    let mut root = fs.root();
    let data: Vec<u8> = (0..100_000u32).map(|i| (i % 253) as u8).collect();
    let f = fs.write_file(&mut root, "Test Image.iso", &data).unwrap();
    assert!(f.no_fat_chain);
    let ext = fs.extents(&f).unwrap();
    assert_eq!(ext.len(), 1);
    assert_eq!(ext[0].len, data.len() as u64);
    let again = fs.lookup("/test image.ISO").unwrap();
    assert_eq!(fs.read_to_vec(&again).unwrap(), data);
    assert_eq!(
        fs.write_file(&mut root, "TEST IMAGE.iso", b"x"),
        Err(Error::Exists)
    );
    let free_before = fs.free_clusters().unwrap();
    fs.remove(&again).unwrap();
    assert_eq!(fs.free_clusters().unwrap(), free_before + 25);
    assert_eq!(fs.lookup("Test Image.iso"), Err(Error::NotFound));
    fs.sync().unwrap();
}

#[test]
fn directories_grow() {
    let mut fs = fresh(32, Some(4096));
    let mut d = fs.mkdir_all("/a/b").unwrap();
    // 4096-byte clusters hold 128 slots; each file with a short name takes 3.
    for i in 0..100 {
        fs.write_file(&mut d, &format!("file-{i:03}.bin"), &[i as u8; 10])
            .unwrap();
    }
    let list = fs.read_dir(&d).unwrap();
    assert_eq!(list.len(), 100);
    let d2 = fs.lookup("a/b").unwrap();
    assert!(d2.data_length > 4096);
    let f = fs.lookup("/A/B/FILE-099.BIN").unwrap();
    assert_eq!(fs.read_to_vec(&f).unwrap(), [99u8; 10]);
    // Root grows too (FAT chain).
    let mut root = fs.root();
    for i in 0..60 {
        fs.mkdir(&mut root, &format!("dir{i}")).unwrap();
    }
    assert_eq!(fs.read_dir(&fs.root()).unwrap().len(), 61);
}

#[test]
fn long_and_unicode_names() {
    let mut fs = fresh(16, None);
    let mut root = fs.root();
    let name = "ubuntu-26.04-desktop-amd64 — édition spéciale (ÆØÅ).iso";
    fs.write_file(&mut root, name, b"hello").unwrap();
    let n = fs.lookup(&name.to_uppercase()).unwrap();
    assert_eq!(n.name, name);
    assert_eq!(
        fs.write_file(&mut root, "bad/name", b""),
        Err(Error::InvalidName)
    );
}

#[test]
fn no_space_contiguous() {
    let mut fs = fresh(16, None);
    let mut root = fs.root();
    let free = u64::from(fs.largest_free_run().unwrap()) * fs.cluster_size();
    assert_eq!(
        fs.create_contiguous(&mut root, "big", free + 1),
        Err(Error::NoSpace)
    );
    let n = fs.create_contiguous(&mut root, "big", free).unwrap();
    assert_eq!(fs.runs(&n).unwrap().len(), 1);
    assert_eq!(fs.largest_free_run().unwrap(), 0);
}

#[test]
fn layout_sizes() {
    for (mib, cs) in [
        (16u64, 4096u32),
        (300, 32768),
        (40_000, 131072),
        (2_000_000, 131072),
    ] {
        let l = layout(512, mib * 2048, cs).unwrap();
        assert!(u64::from(l.fat_length) * 512 >= (u64::from(l.cluster_count) + 2) * 4);
        assert!(
            u64::from(l.heap_offset) + (u64::from(l.cluster_count) << l.cluster_shift)
                <= mib * 2048
        );
        assert_eq!(default_cluster_size(mib << 20), cs, "{mib}");
    }
    assert!(layout(512, 100, 4096).is_err());
    let _ = "".to_string();
}

/// Model-based test: random file operations on a small volume, checked
/// against an in-memory model after each step and after remounting.
mod model {
    use super::*;
    use alloc::collections::BTreeMap;
    use proptest::prelude::*;

    const DIRS: [&str; 3] = ["", "/a", "/a/b"];
    const NAMES: [&str; 6] = [
        "x.iso",
        "X.ISO",
        "Image été.iso",
        "long name of a file.img",
        "k",
        "K",
    ];

    #[derive(Debug, Clone)]
    enum Op {
        Write {
            dir: usize,
            name: usize,
            len: usize,
            seed: u8,
        },
        Remove {
            dir: usize,
            name: usize,
        },
        Remount,
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            4 => (0..DIRS.len(), 0..NAMES.len(), 0usize..400_000, any::<u8>())
                .prop_map(|(dir, name, len, seed)| Op::Write { dir, name, len, seed }),
            2 => (0..DIRS.len(), 0..NAMES.len()).prop_map(|(dir, name)| Op::Remove { dir, name }),
            1 => Just(Op::Remount),
        ]
    }

    /// Case-insensitive key, as exFAT compares names (ASCII and é here).
    fn key(dir: usize, name: &str) -> (usize, String) {
        (dir, name.to_uppercase())
    }

    fn data(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    fn check(fs: &mut ExFat<RamDevice>, model: &BTreeMap<(usize, String), (String, Vec<u8>)>) {
        for (d, dir) in DIRS.iter().enumerate() {
            let node = if dir.is_empty() {
                fs.root()
            } else {
                fs.lookup(dir).unwrap()
            };
            let mut listed: Vec<String> = fs
                .read_dir(&node)
                .unwrap()
                .into_iter()
                .filter(|n| !n.is_dir())
                .map(|n| n.name)
                .collect();
            listed.sort();
            let mut want: Vec<String> = model
                .iter()
                .filter(|((md, _), _)| *md == d)
                .map(|(_, (n, _))| n.clone())
                .collect();
            want.sort();
            assert_eq!(listed, want, "listing of {dir:?}");
        }
        for ((d, _), (name, bytes)) in model {
            let n = fs.lookup(&format!("{}/{name}", DIRS[*d])).unwrap();
            assert_eq!(n.data_length, bytes.len() as u64);
            assert_eq!(&fs.read_to_vec(&n).unwrap(), bytes, "content of {name}");
            if !bytes.is_empty() {
                assert_eq!(fs.extents(&n).unwrap().len(), 1, "{name} is contiguous");
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn file_operations_match_model(ops in proptest::collection::vec(op(), 1..40)) {
            let mut fs = fresh(8, Some(4096));
            fs.mkdir_all("/a/b").unwrap();
            fs.sync().unwrap();
            let free0 = fs.free_clusters().unwrap();
            let mut model: BTreeMap<(usize, String), (String, Vec<u8>)> = BTreeMap::new();
            for op in ops {
                match op {
                    Op::Write { dir, name, len, seed } => {
                        let name = NAMES[name];
                        let bytes = data(len, seed);
                        let mut node = if DIRS[dir].is_empty() { fs.root() } else { fs.lookup(DIRS[dir]).unwrap() };
                        let free = fs.free_clusters().unwrap();
                        match fs.write_file(&mut node, name, &bytes) {
                            Ok(_) => {
                                prop_assert!(!model.contains_key(&key(dir, name)));
                                model.insert(key(dir, name), (name.to_string(), bytes));
                            }
                            Err(Error::Exists) => prop_assert!(model.contains_key(&key(dir, name))),
                            Err(Error::NoSpace) => {
                                prop_assert_eq!(fs.free_clusters().unwrap(), free, "no leak on NoSpace");
                            }
                            Err(e) => prop_assert!(false, "write {name}: {e}"),
                        }
                    }
                    Op::Remove { dir, name } => {
                        let name = NAMES[name];
                        match fs.lookup(&format!("{}/{name}", DIRS[dir])) {
                            Ok(n) => {
                                prop_assert!(model.remove(&key(dir, name)).is_some());
                                fs.remove(&n).unwrap();
                            }
                            Err(Error::NotFound) => prop_assert!(!model.contains_key(&key(dir, name))),
                            Err(e) => prop_assert!(false, "lookup {name}: {e}"),
                        }
                    }
                    Op::Remount => {
                        fs.sync().unwrap();
                        let dev = fs.into_device();
                        fs = ExFat::open(dev).unwrap();
                    }
                }
                check(&mut fs, &model);
            }
            // Everything removed: all the file clusters are free again.
            for ((d, _), (name, _)) in core::mem::take(&mut model) {
                let n = fs.lookup(&format!("{}/{name}", DIRS[d])).unwrap();
                fs.remove(&n).unwrap();
            }
            fs.sync().unwrap();
            let mut fs = ExFat::open(fs.into_device()).unwrap();
            prop_assert_eq!(fs.free_clusters().unwrap(), free0);
            check(&mut fs, &model);
        }
    }
}

#[test]
fn shrink_keeps_files() {
    let mut fs = fresh(64, None);
    let mut root = fs.root();
    let data: alloc::vec::Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    fs.write_file(&mut root, "keep.bin", &data).unwrap();
    fs.sync().unwrap();
    let min = fs.min_size().unwrap();
    assert!(min < 8 << 20, "{min}");
    // Not below the last allocated cluster.
    assert!(fs.shrink(min - 1).is_err());
    let new = fs.shrink(48 << 20).unwrap();
    assert!(new <= 48 << 20 && new > 47 << 20, "{new}");
    let dev = fs.into_device();
    let mut fs = ExFat::open(dev).unwrap();
    assert_eq!(fs.boot_sector().volume_length * 512, new);
    let n = fs.lookup("/keep.bin").unwrap();
    assert_eq!(fs.read_to_vec(&n).unwrap(), data);
    // Both boot regions are valid copies.
    let mut dev = fs.into_device();
    assert!(boot::verify_region(&mut dev, 512, 12).unwrap());
    let mut a = alloc::vec![0u8; 12 * 512];
    let mut b = alloc::vec![0u8; 12 * 512];
    dev.read_at(0, &mut a).unwrap();
    dev.read_at(12 * 512, &mut b).unwrap();
    assert_eq!(a, b);
    // Still writable after the shrink, within the new size.
    let mut fs = ExFat::open(dev).unwrap();
    let mut root = fs.root();
    fs.write_file(&mut root, "more.bin", &data).unwrap();
    fs.sync().unwrap();
}

#[test]
fn shrink_refuses_dirty_volume() {
    let mut fs = fresh(64, None);
    let flags = fs.bs.volume_flags | FLAG_VOLUME_DIRTY;
    fs.write_flags(flags).unwrap();
    fs.bs.volume_flags = flags;
    assert!(fs.shrink(48 << 20).is_err());
}

#[test]
fn shrink_frees_bitmap_clusters() {
    // 512-byte clusters: the bitmap spans 32 clusters, 24 after the shrink.
    let mut fs = fresh(64, Some(512));
    let used_before = fs.boot_sector().cluster_count - fs.free_clusters().unwrap();
    fs.shrink(48 << 20).unwrap();
    let dev = fs.into_device();
    let mut fs = ExFat::open(dev).unwrap();
    let count = fs.boot_sector().cluster_count;
    assert_eq!(fs.bitmap_len, u64::from(count).div_ceil(8));
    let used_after = count - fs.free_clusters().unwrap();
    assert_eq!(used_after, used_before - 8);
    let mut root = fs.root();
    fs.write_file(&mut root, "x.bin", &[7u8; 100_000]).unwrap();
    fs.sync().unwrap();
}

#[test]
fn dirty_at_mount_stays_dirty() {
    let flags = |fs: &mut ExFat<RamDevice>| {
        let mut b = [0u8; 2];
        fs.device().read_at(106, &mut b).unwrap();
        u16::from_le_bytes(b) & FLAG_VOLUME_DIRTY != 0
    };
    let mut fs = fresh(64, None);
    let mut root = fs.root();
    fs.write_file(&mut root, "a", b"1").unwrap();
    assert!(flags(&mut fs));
    fs.sync().unwrap();
    assert!(!flags(&mut fs) && !fs.was_dirty());
    let n = fs.lookup("/a").unwrap();
    fs.remove(&n).unwrap();
    let mut fs = ExFat::open(fs.into_device()).unwrap();
    assert!(fs.was_dirty());
    let mut root = fs.root();
    fs.write_file(&mut root, "b", b"2").unwrap();
    fs.sync().unwrap();
    assert!(flags(&mut fs), "left for a checker");
}

#[test]
fn bitmap_counts() {
    let mut fs = fresh(64, Some(512));
    let total = fs.cluster_count();
    let free = fs.free_clusters().unwrap();
    let run = fs.largest_free_run().unwrap();
    let mut root = fs.root();
    // Odd sizes, so runs end inside bitmap bytes.
    fs.write_file(&mut root, "a", &[1; 512 * 3]).unwrap();
    fs.write_file(&mut root, "b", &[1; 512 * 13]).unwrap();
    let a = fs.lookup("/a").unwrap();
    fs.remove(&a).unwrap();
    assert_eq!(fs.free_clusters().unwrap(), free - 13);
    assert_eq!(fs.largest_free_run().unwrap(), run - 16);
    let slow = (2..total + 2)
        .filter(|&c| fs.cluster_is_free(c).unwrap())
        .count() as u32;
    assert_eq!(slow, free - 13);
}

#[test]
fn contiguous_aligned() {
    let mut fs = fresh(64, Some(512));
    let mut root = fs.root();
    for phase in [0u64, 512, 1536] {
        fs.write_file(&mut root, &format!("pad{phase}"), b"x")
            .unwrap();
        let f = fs
            .create_contiguous_aligned(&mut root, &format!("f{phase}"), 3 * 4096, phase, 4096)
            .unwrap();
        let runs = fs.runs(&f).unwrap();
        assert_eq!(runs.len(), 1);
        let at = fs.cluster_offset(runs[0].first).unwrap();
        assert_eq!((phase + at) % 4096, 0, "phase {phase}");
    }
}
