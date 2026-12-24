//! Puts `armefi.ld` on the linker's search path (`-Tarmefi.ld`, see
//! .cargo/config.toml).
fn main() {
    println!("cargo:rerun-if-changed=armefi.ld");
    println!(
        "cargo:rustc-link-search={}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap()
    );
}
