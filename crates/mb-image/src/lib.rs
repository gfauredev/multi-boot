//! Pure boot planning: from facts about an image and its environment to a
//! [`BootPlan`] the firmware app executes. No I/O, fully host-testable; the
//! host tool's `explain` command prints the same plan.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod content;
pub mod freebsd;
pub mod persist;
pub mod quirks;
pub mod scan;
pub mod windows;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

pub use content::{Content, DiskInfo, EfiInfo, Scheme};
pub use mb_config::{Config, HandoffId, Mode};
use mb_iso::IsoInfo;

/// Safety margin of RAM left to the OS when using the RAM disk strategy.
pub const RAM_MARGIN: u64 = 512 << 20;

/// What we know about an image file.
#[derive(Debug, Clone)]
pub struct ImageFacts {
    /// Path on the data partition.
    pub path: String,
    pub size: u64,
    /// What the file holds, or why it is not usable.
    pub content: Result<Content, String>,
    /// Number of disk extents holding the file.
    pub fragments: usize,
    /// Byte offset on the *disk* when the file is contiguous.
    pub disk_offset: Option<u64>,
}

impl ImageFacts {
    pub fn iso(&self) -> Option<&IsoInfo> {
        match &self.content {
            Ok(Content::Iso(i)) => Some(i),
            _ => None,
        }
    }
    pub fn disk(&self) -> Option<&DiskInfo> {
        match &self.content {
            Ok(Content::Disk(d)) => Some(d),
            _ => None,
        }
    }
    /// One line for menus and listings: the ISO label, the kind of image,
    /// or why it is not usable.
    pub fn label(&self) -> String {
        match &self.content {
            Ok(c) => c.label(),
            Err(e) => format!("<{e}>"),
        }
    }
}

/// What we know about the machine and the boot disk.
#[derive(Debug, Clone, Default)]
pub struct EnvFacts {
    pub disk_block_size: u32,
    pub disk_writable: bool,
    /// Free conventional memory in bytes, if known.
    pub free_ram: Option<u64>,
    /// Firmware provides `EFI_RAM_DISK_PROTOCOL`.
    pub ram_disk_protocol: bool,
    /// Firmware provides `EFI_ACPI_TABLE_PROTOCOL`.
    pub acpi_table_protocol: bool,
    /// PE machine type of the running firmware app (`.efi` images must
    /// match); `None`: not checked.
    pub efi_machine: Option<u16>,
    /// Free entries in the boot disk's partition table, for windows;
    /// `None`: not checked.
    pub free_table_entries: Option<usize>,
}

/// Presentation chosen for the firmware phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Medium {
    Cd,
    Disk,
    /// No medium: the file (a UEFI application) is loaded and started.
    File,
}

impl Medium {
    /// Block size of the virtual device (0: none).
    pub fn block_size(self) -> u32 {
        match self {
            Medium::Cd => 2048,
            Medium::Disk => 512,
            Medium::File => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootPlan {
    pub medium: Medium,
    pub handoff: HandoffId,
    pub rejected: Vec<(HandoffId, String)>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotBootable(pub String);

impl fmt::Display for NotBootable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for BootPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.medium {
            Medium::File => writeln!(f, "medium:  none (the file is loaded and started)")?,
            m => writeln!(f, "medium:  {m:?} ({}-byte blocks)", m.block_size())?,
        }
        writeln!(f, "handoff: {}", self.handoff.name())?;
        for (h, why) in &self.rejected {
            writeln!(f, "  rejected {}: {why}", h.name())?;
        }
        for w in &self.warnings {
            writeln!(f, "warning: {w}")?;
        }
        Ok(())
    }
}

/// Why a handoff can or cannot be used.
pub fn applicability(
    h: HandoffId,
    img: &ImageFacts,
    env: &EnvFacts,
    cfg: &Config,
) -> Result<(), String> {
    match h {
        HandoffId::FirmwareOnly => Ok(()),
        HandoffId::PartitionWindow => {
            if !cfg.partition_window {
                return Err("disabled in configuration".into());
            }
            let Some(off) = img.disk_offset else {
                return Err(format!("image is fragmented ({} extents)", img.fragments));
            };
            if !env.disk_writable {
                return Err("boot disk is write-protected".into());
            }
            if env.disk_block_size == 0 || off % u64::from(env.disk_block_size) != 0 {
                return Err("image is not aligned to the disk block size".into());
            }
            let bs = u64::from(env.disk_block_size);
            let need = match img.disk() {
                Some(d) => windows_needed(d),
                None => {
                    if cfg
                        .image(&img.path)
                        .and_then(|c| c.persistence.as_ref())
                        .is_some()
                    {
                        2
                    } else {
                        1
                    }
                }
            };
            if let Some(free) = env.free_table_entries
                && free < need
            {
                return Err(format!(
                    "{need} partition windows needed, {free} free partition-table entries"
                ));
            }
            if let Some(d) = img.disk() {
                for p in &d.parts {
                    let Some(start) = p.first_lba.checked_mul(512) else {
                        return Err("partition inside the image overflows offset".into());
                    };
                    let Some(len) = p.blocks.checked_mul(512) else {
                        return Err("partition inside the image overflows length".into());
                    };
                    if len == 0 || start.checked_add(len).is_none_or(|e| e > img.size) {
                        return Err("partitions inside the image exceed image size".into());
                    }
                    if start % bs != 0 {
                        return Err(
                            "partitions inside the image are not aligned to the disk block size"
                                .into(),
                        );
                    }
                }
            }
            Ok(())
        }
        HandoffId::RamDisk => {
            if !env.ram_disk_protocol && !env.acpi_table_protocol {
                return Err("firmware has neither RAM disk nor ACPI table protocol".into());
            }
            if let Some(max) = cfg.ram_disk_max_mib
                && img.size > max.saturating_mul(1 << 20)
            {
                return Err(format!("image larger than configured limit ({max} MiB)"));
            }
            match env.free_ram {
                Some(free) if img.size.saturating_add(RAM_MARGIN) <= free => Ok(()),
                Some(free) => Err(format!(
                    "not enough RAM ({} MiB free, {} MiB needed)",
                    free >> 20,
                    img.size.saturating_add(RAM_MARGIN) >> 20
                )),
                None => Err("free RAM unknown".into()),
            }
        }
    }
}

/// Partition windows a disk image needs: one per partition, or one for a
/// whole-image file system.
pub fn windows_needed(d: &DiskInfo) -> usize {
    d.parts.len().max(1)
}

/// The partition windows exposing a disk image's partitions (or its
/// whole-image file system) on the boot disk, so the booted OS finds them
/// by PARTUUID (GPT images), UUID or label. `offset` is the image's byte
/// offset on the disk, `bs` the disk's block size; `nonce` makes unique
/// GUIDs where the image has none.
pub fn disk_windows(
    d: &DiskInfo,
    offset: u64,
    size: u64,
    bs: u32,
    nonce: u64,
) -> Result<Vec<mb_gpt::WindowSpec>, String> {
    if bs == 0 {
        return Err("invalid disk block size".into());
    }
    let bs = u64::from(bs);
    let made_guid = |i: u32| {
        let mut g = [0u8; 16];
        g[..8].copy_from_slice(&nonce.to_le_bytes());
        g[8..12].copy_from_slice(&i.to_le_bytes());
        g[12..].copy_from_slice(b"mbwi");
        mb_gpt::Guid::from_random(g)
    };
    let span = |start: u64, len: u64| -> Result<(u64, u64), String> {
        if len == 0 {
            return Err("empty partition in image".into());
        }
        let end = start
            .checked_add(len)
            .filter(|&e| e <= size)
            .ok_or("partition beyond the end of the image")?;
        let disk_start = offset
            .checked_add(start)
            .ok_or("partition offset overflow")?;
        let disk_end = offset.checked_add(end).ok_or("partition offset overflow")?;
        if !disk_start.is_multiple_of(bs) {
            return Err("partition not aligned to the disk block size".into());
        }
        let first = disk_start / bs;
        let last = disk_end
            .div_ceil(bs)
            .checked_sub(1)
            .ok_or("empty partition in image")?;
        Ok((first, last))
    };
    if d.parts.is_empty() {
        let (first, last) = span(0, size)?;
        return Ok(alloc::vec![mb_gpt::WindowSpec {
            label: String::from("image"),
            type_guid: mb_gpt::Guid::BASIC_DATA,
            unique_guid: made_guid(0),
            attributes: 0,
            first,
            last,
        }]);
    }
    d.parts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let start = p
                .first_lba
                .checked_mul(512)
                .ok_or("partition offset overflow")?;
            let len = p
                .blocks
                .checked_mul(512)
                .ok_or("partition length overflow")?;
            let (first, last) = span(start, len)?;
            let (unique_guid, attributes) = match p.gpt {
                Some((_, u, a)) => (u, a),
                None => (made_guid((i as u32).saturating_add(1)), 0),
            };
            Ok(mb_gpt::WindowSpec {
                label: if p.name.is_empty() {
                    format!("image-p{}", i + 1)
                } else {
                    p.name.clone()
                },
                type_guid: p.gpt_type(),
                unique_guid,
                attributes,
                first,
                last,
            })
        })
        .collect()
}

/// Computes the boot plan for an image.
pub fn plan(img: &ImageFacts, env: &EnvFacts, cfg: &Config) -> Result<BootPlan, NotBootable> {
    let content = img
        .content
        .as_ref()
        .map_err(|e| NotBootable(format!("not a usable image: {e}")))?;
    let iso = match content {
        Content::Iso(i) => i,
        Content::Efi(e) => return plan_efi(e, env),
        Content::Disk(d) => {
            if !d.uefi_bootable() {
                return Err(NotBootable(
                    "disk image without an EFI system or FAT partition (BIOS-only?)".into(),
                ));
            }
            return choose_handoff(img, env, cfg, Medium::Disk);
        }
    };
    if !iso.uefi_bootable() {
        return Err(NotBootable(
            "image has no UEFI boot entry (BIOS-only?)".into(),
        ));
    }
    let per = cfg.image(&img.path);
    let has_el_torito = iso.efi_entries().next().is_some();
    let medium = match per.and_then(|p| p.mode).unwrap_or_default() {
        Mode::Cd if has_el_torito => Medium::Cd,
        Mode::Cd => {
            return Err(NotBootable(
                "CD mode requested but no EFI El Torito entry".into(),
            ));
        }
        Mode::Disk if iso.hybrid.has_esp => Medium::Disk,
        Mode::Disk => {
            return Err(NotBootable(
                "disk mode requested but no embedded ESP".into(),
            ));
        }
        Mode::Auto if has_el_torito => Medium::Cd,
        Mode::Auto => Medium::Disk,
    };
    choose_handoff(img, env, cfg, medium)
}

/// A UEFI application: started from memory, never needs its file again.
fn plan_efi(e: &EfiInfo, env: &EnvFacts) -> Result<BootPlan, NotBootable> {
    if e.subsystem != content::SUBSYSTEM_EFI_APPLICATION {
        return Err(NotBootable(format!(
            "PE image is not a UEFI application (subsystem {})",
            e.subsystem
        )));
    }
    if let Some(m) = env.efi_machine
        && m != e.machine
    {
        return Err(NotBootable(format!(
            "built for {}, this machine runs {}",
            content::machine_name(e.machine),
            content::machine_name(m)
        )));
    }
    Ok(BootPlan {
        medium: Medium::File,
        handoff: HandoffId::FirmwareOnly,
        rejected: Vec::new(),
        warnings: Vec::new(),
    })
}

fn choose_handoff(
    img: &ImageFacts,
    env: &EnvFacts,
    cfg: &Config,
    medium: Medium,
) -> Result<BootPlan, NotBootable> {
    let per = cfg.image(&img.path);
    let order: Vec<HandoffId> = match per.and_then(|p| p.handoff) {
        Some(h) => alloc::vec![h],
        None if cfg.handoff_order.is_empty() => HandoffId::ALL.to_vec(),
        None => cfg.handoff_order.clone(),
    };
    let mut rejected = Vec::new();
    let mut warnings = Vec::new();
    for h in order {
        match applicability(h, img, env, cfg) {
            Ok(()) => {
                if h == HandoffId::FirmwareOnly {
                    warnings.push("the booted OS will not see its medium after leaving firmware; \
                                   fine for EFI tools, live systems will likely fail to find their root"
                        .into());
                }
                return Ok(BootPlan {
                    medium,
                    handoff: h,
                    rejected,
                    warnings,
                });
            }
            Err(why) => rejected.push((h, why)),
        }
    }
    Err(NotBootable(format!(
        "no applicable handoff: {}",
        rejected
            .iter()
            .map(|(h, w)| format!("{}: {w}", h.name()))
            .collect::<Vec<_>>()
            .join("; ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mb_iso::{BootEntry, Hybrid};

    fn iso() -> IsoInfo {
        IsoInfo {
            label: "X".into(),
            volume_size: 1 << 30,
            boot_entries: alloc::vec![BootEntry {
                platform: 0xEF,
                bootable: true,
                media_type: 0,
                load_segment: 0,
                sector_count: 0,
                load_rba: 40,
                image_len: 1 << 20,
                fat: true,
            }],
            hybrid: Hybrid::default(),
            has_joliet: false,
            has_udf: false,
        }
    }
    fn facts(contig: bool) -> ImageFacts {
        ImageFacts {
            path: "/a.iso".into(),
            size: 1 << 30,
            content: Ok(Content::Iso(iso())),
            fragments: if contig { 1 } else { 3 },
            disk_offset: contig.then_some(1 << 20),
        }
    }
    fn env() -> EnvFacts {
        EnvFacts {
            disk_block_size: 512,
            disk_writable: true,
            free_ram: Some(4 << 30),
            ram_disk_protocol: true,
            acpi_table_protocol: true,
            efi_machine: Some(content::MACHINE_X64),
            free_table_entries: Some(1),
        }
    }

    #[test]
    fn window_preferred() {
        let p = plan(&facts(true), &env(), &Config::default()).unwrap();
        assert_eq!(
            (p.medium, p.handoff),
            (Medium::Cd, HandoffId::PartitionWindow)
        );
    }

    #[test]
    fn fragmented_falls_back_to_ram() {
        let p = plan(&facts(false), &env(), &Config::default()).unwrap();
        assert_eq!(p.handoff, HandoffId::RamDisk);
        assert_eq!(p.rejected[0].0, HandoffId::PartitionWindow);
    }

    #[test]
    fn small_ram_and_read_only_fall_back_to_firmware() {
        let mut e = env();
        e.free_ram = Some(1 << 30);
        e.disk_writable = false;
        let p = plan(&facts(true), &e, &Config::default()).unwrap();
        assert_eq!(p.handoff, HandoffId::FirmwareOnly);
        assert_eq!(p.rejected.len(), 2);
        assert_eq!(p.warnings.len(), 1);
    }

    #[test]
    fn per_image_override() {
        let cfg =
            Config::from_json(br#"{"images":[{"path":"a.iso","handoff":"ram-disk"}]}"#).unwrap();
        assert_eq!(
            plan(&facts(true), &env(), &cfg).unwrap().handoff,
            HandoffId::RamDisk
        );
        let mut e = env();
        e.free_ram = Some(0);
        assert!(plan(&facts(true), &e, &cfg).is_err());
    }

    fn disk_facts(parts: usize) -> ImageFacts {
        let part = |i: u64| content::DiskPart {
            first_lba: 2048 * (i + 1),
            blocks: 2048,
            gpt: Some((mb_gpt::Guid::EFI_SYSTEM, mb_gpt::Guid([i as u8 + 1; 16]), 0)),
            mbr_type: 0,
            name: format!("p{i}"),
            esp: i == 0,
            fat_like: i == 0,
        };
        ImageFacts {
            path: "/d.img".into(),
            size: 64 << 20,
            content: Ok(Content::Disk(DiskInfo {
                scheme: Scheme::Gpt,
                parts: (0..parts as u64).map(part).collect(),
                whole_fs: None,
                bios_bootable: false,
            })),
            fragments: 1,
            disk_offset: Some(1 << 20),
        }
    }

    #[test]
    fn disk_images() {
        let mut e = env();
        e.free_table_entries = Some(2);
        let p = plan(&disk_facts(2), &e, &Config::default()).unwrap();
        assert_eq!(
            (p.medium, p.handoff),
            (Medium::Disk, HandoffId::PartitionWindow)
        );
        // Not enough table entries: the RAM disk.
        let p = plan(&disk_facts(3), &e, &Config::default()).unwrap();
        assert_eq!(p.handoff, HandoffId::RamDisk);
        assert!(p.rejected[0].1.contains("3 partition windows needed"));
        // No ESP or FAT partition: not for UEFI.
        let mut f = disk_facts(1);
        if let Ok(Content::Disk(d)) = &mut f.content {
            d.parts[0].fat_like = false;
        }
        assert!(plan(&f, &e, &Config::default()).is_err());

        let Some(d) = disk_facts(2).disk().cloned() else {
            panic!()
        };
        let w = disk_windows(&d, 1 << 20, 64 << 20, 512, 7).unwrap();
        assert_eq!(w.len(), 2);
        assert_eq!((w[0].first, w[0].last), (2048 + 2048, 2048 + 4095));
        assert_eq!(w[1].unique_guid, mb_gpt::Guid([2; 16]));
        assert_eq!(w[0].type_guid, mb_gpt::Guid::EFI_SYSTEM);
        // 4096-byte disk blocks: offsets must align.
        assert!(disk_windows(&d, (1 << 20) + 512, 64 << 20, 4096, 7).is_err());
        // A partition beyond the image.
        assert!(disk_windows(&d, 1 << 20, 2 << 20, 512, 7).is_err());
    }

    #[test]
    fn efi_applications() {
        let mut f = facts(true);
        f.content = Ok(Content::Efi(EfiInfo {
            machine: content::MACHINE_X64,
            subsystem: 10,
        }));
        let p = plan(&f, &env(), &Config::default()).unwrap();
        assert_eq!(
            (p.medium, p.handoff),
            (Medium::File, HandoffId::FirmwareOnly)
        );
        assert!(p.warnings.is_empty());
        f.content = Ok(Content::Efi(EfiInfo {
            machine: content::MACHINE_AA64,
            subsystem: 10,
        }));
        assert!(plan(&f, &env(), &Config::default()).is_err());
        f.content = Ok(Content::Efi(EfiInfo {
            machine: content::MACHINE_X64,
            subsystem: 11,
        }));
        assert!(plan(&f, &env(), &Config::default()).is_err());
    }

    #[test]
    fn disk_mode_for_hybrid_only() {
        let mut f = facts(true);
        let mut i = iso();
        i.boot_entries.clear();
        i.hybrid = Hybrid {
            mbr: true,
            gpt: true,
            has_esp: true,
        };
        f.content = Ok(Content::Iso(i));
        assert_eq!(
            plan(&f, &env(), &Config::default()).unwrap().medium,
            Medium::Disk
        );
        // An x86 entry: BIOS boot code is not bootable here, a FAT image
        // (an EFI image tagged x86, as OPNsense's) is.
        let mut i = iso();
        i.boot_entries[0].platform = 0;
        i.boot_entries[0].fat = false;
        f.content = Ok(Content::Iso(i));
        assert!(plan(&f, &env(), &Config::default()).is_err());
        let mut i = iso();
        i.boot_entries[0].platform = 0;
        f.content = Ok(Content::Iso(i));
        assert_eq!(
            plan(&f, &env(), &Config::default()).unwrap().medium,
            Medium::Cd
        );
    }

    #[test]
    fn iso_partition_window_checks_free_table_entries() {
        let f = facts(true);
        let mut e = env();
        e.free_table_entries = Some(0);
        let p = plan(&f, &e, &Config::default()).unwrap();
        assert_eq!(p.handoff, HandoffId::RamDisk);
        assert!(
            p.rejected
                .iter()
                .any(|(h, r)| *h == HandoffId::PartitionWindow && r.contains("1 partition window"))
        );
        // With persistence configured, 1 free entry is insufficient (needs 2).
        e.free_table_entries = Some(1);
        let mut cfg = Config::default();
        cfg.images.push(mb_config::ImageConfig {
            path: f.path.clone(),
            persistence: Some("/persistence/test.dat".into()),
            ..Default::default()
        });
        let p = plan(&f, &e, &cfg).unwrap();
        assert_eq!(p.handoff, HandoffId::RamDisk);
        assert!(
            p.rejected
                .iter()
                .any(|(h, r)| *h == HandoffId::PartitionWindow && r.contains("2 partition windows"))
        );
    }
}
