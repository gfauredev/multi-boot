fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rerun-if-changed=link.ld");
    // Only for the target the loader is built for (see .cargo/config.toml).
    if std::env::var("TARGET").unwrap_or_default() == "i586-unknown-linux-gnu" {
        println!("cargo:rustc-link-arg-bins=-T{dir}/link.ld");
        println!("cargo:rustc-link-arg-bins=--no-pie");
    }
}
