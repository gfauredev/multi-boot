//! Embeds the UEFI binaries found in `$MB_EFI_DIR` (set by the Nix build),
//! the BIOS boot code from its `bios/` subdirectory and the Windows Setup
//! helper from `windows/`.
use std::{env, fs, path::PathBuf};

const NAMES: [&str; 3] = ["BOOTX64.EFI", "BOOTAA64.EFI", "BOOTIA32.EFI"];

fn main() {
    println!("cargo:rerun-if-env-changed=MB_EFI_DIR");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("embedded.rs");
    let mut code = String::from("pub static EMBEDDED_EFI: &[(&str, &[u8])] = &[\n");
    if let Ok(dir) = env::var("MB_EFI_DIR") {
        for name in NAMES {
            let p = PathBuf::from(&dir).join(name);
            if p.exists() {
                println!("cargo:rerun-if-changed={}", p.display());
                code += &format!(
                    "    ({name:?}, include_bytes!({:?})),\n",
                    p.display().to_string()
                );
            }
        }
    }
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
    let helper = env::var("MB_EFI_DIR")
        .ok()
        .map(|d| PathBuf::from(d).join("windows/mbwin-x64.exe"))
        .filter(|p| p.exists());
    match helper {
        Some(p) => {
            println!("cargo:rerun-if-changed={}", p.display());
            code += &format!(
                "pub static EMBEDDED_WINHELPER: Option<&[u8]> = Some(include_bytes!({:?}));\n",
                p.display().to_string()
            )
        }
        None => code += "pub static EMBEDDED_WINHELPER: Option<&[u8]> = None;\n",
    }
    fs::write(out, code).unwrap();
}
