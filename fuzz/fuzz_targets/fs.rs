//! The data partition as the menu and the CLI see it (exFAT or FAT32,
//! probed): the image scan of the whole tree, file reads.
#![no_main]
include!("common.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    for bs in [512, 4096] {
        let Ok(mut fs) = mb_fs::DataFs::open(Disk { data, bs }) else {
            continue;
        };
        let cfg = mb_config::Config::default();
        for found in mb_image::scan::scan(&mut fs, &cfg) {
            let _ = mb_image::scan::facts(&mut fs, &found, 0);
        }
        for path in [
            "/multiboot/config.json",
            "/multiboot/log.txt",
            "/autounattend.xml",
        ] {
            if let Ok(n) = fs.lookup(path)
                && n.data_length <= 1 << 20
            {
                let _ = fs.read_to_vec(&n);
            }
        }
    }
});
