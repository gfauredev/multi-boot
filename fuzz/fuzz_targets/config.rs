//! /multiboot/config.json.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    if let Ok(cfg) = mb_config::Config::from_json(data) {
        // What is written back parses again, to the same configuration.
        let again = mb_config::Config::from_json(cfg.to_json().as_bytes()).expect("round trip");
        assert_eq!(again.to_json(), cfg.to_json());
    }
});
