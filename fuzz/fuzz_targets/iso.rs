//! ISO 9660 / Joliet / El Torito / UDF detection and the directory walk,
//! then what persistence and boot quirks read and patch (boot
//! configurations).
#![no_main]
include!("common.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let mut dev = device(data, 2048);
    let len = data.len() as u64;
    let _ = mb_iso::probe(&mut dev, len);
    let mut n = 0u32;
    let _ = mb_iso::dir::walk(&mut dev, len, |_| n += 1);
    if mb_image::persist::family(&mut dev, len).is_ok() {
        let _ = mb_image::persist::overlay(&mut dev, len, "persistent");
    }
    let _ = mb_image::quirks::overlay(&mut dev, len);
    if let Ok(text) = core::str::from_utf8(data) {
        let _ = mb_image::persist::patch_cfg(text, "persistent");
        let _ = mb_image::quirks::Quirk::Proxmox.patch(text);
    }
});
