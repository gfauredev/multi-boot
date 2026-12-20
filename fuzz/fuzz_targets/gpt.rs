//! Partition tables: GPT (both copies, entries), MBR, and disk images.
#![no_main]
include!("common.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    for bs in [512, 4096] {
        let mut dev = Disk { data, bs };
        let _ = mb_gpt::Table::read(&mut dev);
        let _ = mb_gpt::mbr::Mbr::read(&mut dev);
        let _ = mb_image::content::probe_disk(&mut dev);
    }
    if data.len() >= 512 {
        let _ = mb_gpt::mbr::Mbr::parse(&data[..512]);
    }
});
