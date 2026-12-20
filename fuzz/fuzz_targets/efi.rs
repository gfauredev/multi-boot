//! PE/COFF headers of .efi files and loaders found in images.
#![no_main]
include!("common.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let mut dev = device(data, 512);
    let _ = mb_image::content::probe_efi(&mut dev, data.len() as u64);
    let _ = mb_image::freebsd::is_freebsd_efi_loader(data);
});
