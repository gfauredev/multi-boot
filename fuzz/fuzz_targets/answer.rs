//! Windows Setup: the user's answer file merged into multiboot's (the XML
//! scanner), the handoff note, the loader checks.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    if let Ok(text) = core::str::from_utf8(data) {
        if let Ok(merged) = mb_image::windows::answer_file(Some(text), 0x0123_4567_89ab_cdef) {
            assert!(mb_image::windows::is_answer_for(
                merged.as_bytes(),
                0x0123_4567_89ab_cdef
            ));
        }
        let _ = mb_image::windows::parse_note(text);
    }
    let _ = mb_image::windows::is_ours(data);
    let _ = mb_image::windows::is_windows_efi_loader(data);
    let _ = mb_image::windows::is_windows_bios_image(data);
});
