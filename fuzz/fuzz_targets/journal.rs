//! The boot log: header, ring order, sessions; appending to a damaged one.
#![no_main]
include!("common.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let size = data.len() as u64;
    let _ = mb_journal::Header::parse(data, size);
    if let Some(text) = mb_journal::ordered_text(data) {
        let _ = mb_journal::sessions(&text);
    }
    let size = (size.div_ceil(512) * 512).max(1024);
    let mut v = data.to_vec();
    v.resize(size as usize, 0);
    let dev = mb_blockdev::RamDevice::new(v, 512);
    if let Ok(mut j) = mb_journal::Journal::open(dev, size) {
        let _ = j.append_session("fuzz", "a line\n");
        let dev = j.into_inner();
        let _ = mb_journal::ordered_text(dev.data());
    }
});
