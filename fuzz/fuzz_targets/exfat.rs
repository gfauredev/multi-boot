//! exFAT: mount, every directory (bounded), file extents and contents.
#![no_main]
include!("common.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let Ok(mut fs) = mb_exfat::ExFat::open(Disk { data, bs: 512 }) else {
        return;
    };
    let mut todo = vec![fs.root()];
    let mut seen = 0;
    while let Some(dir) = todo.pop() {
        let Ok(entries) = fs.read_dir(&dir) else {
            continue;
        };
        for e in entries {
            seen += 1;
            if seen > 1000 {
                return;
            }
            if e.is_dir() {
                todo.push(e);
            } else {
                let _ = fs.extents(&e);
                if e.data_length <= 1 << 20 {
                    let _ = fs.read_to_vec(&e);
                }
            }
        }
    }
    let _ = fs.lookup("/multiboot/config.json");
    let _ = fs.free_clusters();
});
