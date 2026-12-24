//! Embeds the UEFI binaries found in `$MB_EFI_DIR` (set by the Nix build),
//! the BIOS boot code from its `bios/` subdirectory and the Windows Setup
//! helpers from `windows/`.
use std::{env, fs, path::PathBuf};

const NAMES: [&str; 4] = ["BOOTX64.EFI", "BOOTIA32.EFI", "BOOTAA64.EFI", "BOOTARM.EFI"];
const HELPERS: [&str; 3] = ["mbwin-x64.exe", "mbwin-x86.exe", "mbwin-arm64.exe"];

/// `(name, contents)` of the `names` found in `$MB_EFI_DIR/sub`.
fn embed(names: &[&str], sub: &str) -> String {
    let mut code = String::new();
    let Ok(dir) = env::var("MB_EFI_DIR") else {
        return code;
    };
    for name in names {
        let p = PathBuf::from(&dir).join(sub).join(name);
        if p.exists() {
            println!("cargo:rerun-if-changed={}", p.display());
            code += &format!(
                "    ({name:?}, include_bytes!({:?})),\n",
                p.display().to_string()
            );
        }
    }
    code
}

fn main() {
    println!("cargo:rerun-if-env-changed=MB_EFI_DIR");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("embedded.rs");
    let mut code = String::from("pub static EMBEDDED_EFI: &[(&str, &[u8])] = &[\n");
    code += &embed(&NAMES, "");
    code += "];\n";
    let bios = env::var("MB_EFI_DIR")
        .ok()
        .map(|d| PathBuf::from(d).join("bios"))
        .filter(|d| d.join("mbr.bin").exists() && d.join("stage2.bin").exists());
    match bios {
        Some(d) => {
            println!("cargo:rerun-if-changed={}", d.join("mbr.bin").display());
            println!("cargo:rerun-if-changed={}", d.join("stage2.bin").display());
            code += &format!(
                "pub static EMBEDDED_BIOS: Option<(&[u8], &[u8])> = Some((include_bytes!({:?}), include_bytes!({:?})));\n",
                d.join("mbr.bin").display().to_string(),
                d.join("stage2.bin").display().to_string()
            );
        }
        None => code += "pub static EMBEDDED_BIOS: Option<(&[u8], &[u8])> = None;\n",
    }
    code += "pub static EMBEDDED_WINHELPERS: &[(&str, &[u8])] = &[\n";
    code += &embed(&HELPERS, "windows");
    code += "];\n";
    fs::write(out, code).unwrap();
}
