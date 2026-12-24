//! Starting an ISO's El Torito BIOS boot image, as a BIOS would from a CD:
//! the ISO (contiguous on the disk) becomes CD-ROM drive 0xE0 through a
//! resident INT 13h hook, the boot image is loaded at its load segment and
//! started with DL = 0xE0. The partition window (if possible) lets the
//! booted OS find its medium afterwards.
use alloc::format;
use alloc::string::String;
use alloc::vec;
use core::ptr::addr_of;

use mb_blockdev::{BlockDevice, ReadAt, Slice};
use mb_gpt::{Guid, Table};
use mb_image::persist::{Overlay, Persistence};
use mb_image::quirks::Quirk;
use mb_iso::BootEntry;

use crate::bios::{self, Regs};
use crate::disk::BiosDisk;

/// Drive number of the emulated CD-ROM.
pub const CD_DRIVE: u8 = 0xe0;
const STAGING: usize = 0x60000;
/// Interrupt vector borrowed to enter the hook's launcher from protected mode.
const LAUNCH_VECTOR: u8 = 0x66;

unsafe extern "C" {
    static __hook_start: u8;
    static __hook_end: u8;
    static hook_old13: u8;
    static hook_cd: u8;
    static hook_disk: u8;
    static hook_swap_a: u8;
    static hook_swap_b: u8;
    static hook_mode: u8;
    static hook_geom_cx: u8;
    static hook_cyls: u8;
    static hook_ndrives: u8;
    static hook_heads: u8;
    static hook_spt: u8;
    static hook_floppy: u8;
    static hook_ro: u8;
    static hook_iso_lba: u8;
    static hook_iso_sectors: u8;
    static hook_base_sectors: u8;
    static hook_spec: u8;
    static hook_int13: u8;
    static hook_launch: u8;
    static hook_saved_vec: u8;
    static hook_vec_no: u8;
    static hook_img_seg: u8;
    static hook_img_len: u8;
    static hook_load_seg: u8;
    static hook_jmp_off: u8;
    static hook_jmp_seg: u8;
    static hook_ovl_count: u8;
    static hook_ovl_seg: u8;
    static hook_ovl_data: u8;
}

/// Overlay sectors the hook can hold above the protected-mode stack (`0x90000`).
const MAX_OVERLAY: usize = 24;
/// Top of the protected-mode stack (`link.ld`); the resident hook must stay above it.
const HOOK_FLOOR: usize = 0x90000;

macro_rules! sym {
    ($s:ident) => {
        addr_of!($s) as usize
    };
}

pub struct Target<'a> {
    pub path: &'a str,
    pub label: &'a str,
    /// Byte offset of the (contiguous) ISO on the disk.
    pub disk_offset: u64,
    pub size: u64,
    pub entry: &'a BootEntry,
    /// Its persistence (see `persistence_of`).
    pub persistence: Option<&'a Persistence>,
    /// Its boot quirk, when it has no persistence (see `quirk_of`).
    pub quirk: Option<&'a (Quirk, Overlay)>,
}

/// The boot quirk of an ISO (see `mb_image::quirks`), with its overlay,
/// when it has one and the hook can hold the overlay; else logged.
pub fn quirk_of(disk: &mut BiosDisk, iso_offset: u64, iso_len: u64) -> Option<(Quirk, Overlay)> {
    let bs = u64::from(disk.block_size());
    let r = Slice::new(disk, iso_offset / bs, iso_len.div_ceil(bs))
        .map_err(|e| format!("{e}"))
        .and_then(|mut iso| mb_image::quirks::overlay(&mut iso, iso_len));
    match r {
        Ok(Some((q, ov))) if ov.sectors.len() > MAX_OVERLAY => {
            log::warn!(
                "boot quirk not used: {}: {} boot configuration sectors to patch (at most \
                 {MAX_OVERLAY} in BIOS mode)",
                q.name(),
                ov.sectors.len()
            );
            None
        }
        Ok(q) => q,
        Err(e) => {
            log::warn!("boot quirks not checked: {e}");
            None
        }
    }
}

/// The persistence configured for an ISO (`file` on the data partition at
/// `data`), when usable; else logged.
pub fn persistence_of(
    disk: &mut BiosDisk,
    data: (u64, u64),
    file: &str,
    iso_offset: u64,
    iso_len: u64,
) -> Option<Persistence> {
    let found = crate::open_data(disk, data).and_then(|mut fs| {
        let node = fs.lookup(file).map_err(|e| format!("{e}"))?;
        let ext = fs.extents(&node).map_err(|e| format!("{e}"))?;
        match ext.as_slice() {
            [x] if x.len >= node.data_length => Ok((x.disk_offset + data.0, node.data_length)),
            _ => Err("not contiguous".into()),
        }
    });
    let bs = u64::from(disk.block_size());
    let r = Slice::new(disk, iso_offset / bs, iso_len.div_ceil(bs))
        .map_err(|e| format!("{e}"))
        .and_then(|mut iso| mb_image::persist::prepare(file, found, &mut iso, iso_len))
        .and_then(|p| {
            if p.overlay.sectors.len() > MAX_OVERLAY {
                Err(format!(
                    "{} boot configuration sectors to patch (at most {MAX_OVERLAY} in BIOS mode)",
                    p.overlay.sectors.len()
                ))
            } else {
                Ok(p)
            }
        });
    match r {
        Ok(p) => Some(p),
        Err(e) => {
            log::warn!("persistence not used: {e}");
            None
        }
    }
}

/// `windows`: the data partition (byte offset, length) when a Windows
/// boot manager may get the temporary answer file (`mb_image::windows`).
pub fn boot(
    disk: &mut BiosDisk,
    t: &Target<'_>,
    window: bool,
    windows: Option<(u64, u64)>,
    nonce: u64,
) -> Result<(), String> {
    log::info!(
        "booting {} [{}]: El Torito BIOS image at sector {} ({} x 512 bytes, segment {:#x})",
        t.path,
        t.label,
        t.entry.load_rba,
        t.entry.sector_count,
        t.entry.load_segment
    );
    if t.entry.media_type != 0 {
        return boot_floppy(disk, t);
    }
    // 1. The boot image, staged in low memory.
    let count = u64::from(t.entry.sector_count.max(1));
    let len = count * 512;
    if len > 0xf000 {
        return Err(format!("boot image too large ({len} bytes)"));
    }
    let boot_off = t.entry.byte_offset();
    if boot_off.checked_add(len).is_none_or(|end| end > t.size) {
        return Err("El Torito boot image extends past end of ISO".into());
    }
    let read_at = t
        .disk_offset
        .checked_add(boot_off)
        .ok_or("El Torito boot image offset overflow")?;
    let mut img = vec![0u8; len as usize];
    disk.read_at(read_at, &mut img)
        .map_err(|e| format!("reading the boot image: {e}"))?;
    bios::copy_to_low(STAGING, &img);

    let load_seg = if t.entry.load_segment == 0 {
        0x07c0
    } else {
        t.entry.load_segment
    };
    let load_addr = usize::from(load_seg) * 16;
    let load_end = load_addr + len as usize;
    if load_addr < 0x500
        || load_end > HOOK_FLOOR
        || (load_addr < STAGING + len as usize && load_end > STAGING)
    {
        return Err(format!(
            "invalid El Torito load segment {load_seg:#06x} ({len} bytes)"
        ));
    }

    crate::BOOT_STARTED.store(true, core::sync::atomic::Ordering::Relaxed);

    // 1b. Windows Setup: a temporary answer file runs our helper, which
    // attaches the ISO as a DVD drive.
    let windows_image = mb_image::windows::is_windows_bios_image(&img);
    let mut windows_ready = false;
    if windows_image {
        match windows {
            None => log::info!("Windows boot manager; answer file disabled by the configuration"),
            Some(data) => {
                let r = crate::open_data(disk, data)
                    .and_then(|mut fs| mb_image::windows::prepare(&mut fs, t.path, nonce));
                match r {
                    Ok(merged) => {
                        windows_ready = true;
                        log::info!(
                            "Windows boot manager: wrote {}{} and {} (Setup will attach the ISO)",
                            mb_image::windows::ANSWER_PATH,
                            if merged { " (merged with yours)" } else { "" },
                            mb_image::windows::NOTE_PATH
                        );
                    }
                    Err(e) => {
                        log::warn!("Windows Setup will not find its files: {e}");
                        crate::println!("warning: {e}");
                    }
                }
            }
        }
    }

    // 2. Partition window (not for Windows: it ignores the window, whose
    // overlap confuses Setup's disk logic).
    if window && windows_image && windows.is_some() {
        log::info!(
            "Windows boot manager: no partition window (Windows Setup gets the ISO from the answer file's helper)"
        );
    } else if window {
        let bs = u64::from(disk.block_size());
        let mut table = Table::read(disk).map_err(|e| format!("partition table: {e}"))?;
        let first = t.disk_offset / bs;
        let last = t
            .disk_offset
            .checked_add(t.size)
            .ok_or("image offset overflow")?
            .div_ceil(bs)
            .saturating_sub(1);
        let mut specs = vec![mb_gpt::WindowSpec::plain(
            t.label,
            Guid::window(nonce, b"mbwindow"),
            first,
            last,
        )];
        specs.extend(t.persistence.map(|p| p.window(bs, nonce)));
        match table.add_windows(&specs).and_then(|()| table.write(disk)) {
            Ok(()) => {
                log::info!("partition window added at byte {}", t.disk_offset);
                if let Some(w) = specs.get(1) {
                    log::info!(
                        "persistence window: blocks {}..={} (writable)",
                        w.first,
                        w.last
                    );
                }
            }
            Err(e) => log::warn!("no partition window: {e}"),
        }
    }

    // 3. The INT 13h hook, then the boot image.
    let hard_disks: u8 = bios::peek(0x475);
    // Windows Setup takes BIOS drive 0x80 as its system disk when it cannot
    // find its boot device (our CD-ROM): booted from the stick, that is the
    // stick, where it cannot put a system partition. Give 0x80 to the next
    // hard disk instead, as when booting from a DVD.
    let swap = windows_ready && disk.drive == 0x80 && hard_disks >= 2;
    if swap {
        log::info!("Windows boot manager: BIOS drives 0x80 (this stick) and 0x81 swapped");
    }
    // El Torito specification packet (INT 13h AX=4B01h).
    let mut spec = [0u8; 0x13];
    spec[0] = 0x13;
    spec[1] = 0x00; // no emulation
    spec[2] = CD_DRIVE;
    spec[4..8].copy_from_slice(&t.entry.load_rba.to_le_bytes());
    spec[12..14].copy_from_slice(&load_seg.to_le_bytes());
    spec[14..16].copy_from_slice(&t.entry.sector_count.to_le_bytes());
    let overlay = t
        .persistence
        .map(|p| &p.overlay)
        .or(t.quirk.map(|(_, o)| o));
    if let Some((q, o)) = t.quirk {
        log::info!(
            "boot quirk: {}: kernel arguments {:?} added to {}",
            q.name(),
            q.kernel_args(),
            o.patched.join(", ")
        );
    }
    if let Some(p) = t.persistence {
        log::info!(
            "persistence: {} ({}, {} MiB, label {:?}); kernel argument {:?} added to {}",
            p.path,
            p.family.name(),
            p.len >> 20,
            p.family.label(),
            p.family.kernel_args(),
            p.overlay.patched.join(", ")
        );
    }
    log::info!("starting the El Torito boot image (drive {CD_DRIVE:#04x})");
    launch(
        disk,
        &Hook {
            disk_mode: false,
            geometry: (255, 63),
            floppy: 0,
            read_only: false,
            drive: CD_DRIVE,
            first_sector: t.disk_offset / 512,
            sectors: overlay.map_or(t.size, |o| o.len.max(t.size)).div_ceil(2048),
            base_sectors: t.size.div_ceil(2048),
            spec,
            swap,
            image_len: len as u16,
            load_seg,
            overlay,
        },
    )
}

/// An El Torito floppy emulation image: BIOS drive 0x00, read-only, its
/// boot sector started at 0000:7C00 (CD-ROM drivers then find no CD: the
/// ISO is on the stick, not on a drive they can talk to).
fn boot_floppy(disk: &mut BiosDisk, t: &Target<'_>) -> Result<(), String> {
    let (heads, spt, sectors) = t
        .entry
        .bios_floppy()
        .ok_or_else(|| format!("unsupported El Torito media type {}", t.entry.media_type))?;
    let at = t.entry.byte_offset();
    if at
        .checked_add(u64::from(sectors) * 512)
        .is_none_or(|end| end > t.size)
    {
        return Err("El Torito floppy image extends past end of ISO".into());
    }
    let mut boot = [0u8; 512];
    disk.read_at(t.disk_offset + at, &mut boot)
        .map_err(|e| format!("reading the floppy image: {e}"))?;
    crate::BOOT_STARTED.store(true, core::sync::atomic::Ordering::Relaxed);
    bios::copy_to_low(STAGING, &boot);
    log::info!(
        "starting the El Torito floppy image ({} KiB) as drive 0x00",
        sectors / 2
    );
    launch(
        disk,
        &Hook {
            disk_mode: true,
            geometry: (heads, spt),
            floppy: match t.entry.media_type {
                1 => 2,
                2 => 4,
                _ => 6,
            },
            read_only: true,
            drive: 0x00,
            first_sector: (t.disk_offset + at) / 512,
            sectors: u64::from(sectors),
            base_sectors: u64::from(sectors),
            spec: [0; 0x13],
            swap: false,
            image_len: 512,
            load_seg: 0x07c0,
            overlay: None,
        },
    )
}

/// A disk image (`.img`) with BIOS boot code: it replaces the stick's
/// drive number (hard disk emulation in the INT 13h hook) and its sector 0
/// is started at 0000:7C00 like an MBR. `windows`: partition windows for
/// the booted OS (the image's partitions).
pub fn boot_disk(
    disk: &mut BiosDisk,
    path: &str,
    disk_offset: u64,
    size: u64,
    windows: &[mb_gpt::WindowSpec],
) -> Result<(), String> {
    log::info!(
        "booting {path}: disk image as BIOS drive {:#04x}",
        disk.drive
    );
    let mut mbr = [0u8; 512];
    disk.read_at(disk_offset, &mut mbr)
        .map_err(|e| format!("reading the image's sector 0: {e}"))?;
    if mbr[510..] != [0x55, 0xaa] {
        return Err("the image's sector 0 has no boot signature".into());
    }
    crate::BOOT_STARTED.store(true, core::sync::atomic::Ordering::Relaxed);
    bios::copy_to_low(STAGING, &mbr);
    if !windows.is_empty() {
        let mut table = Table::read(disk).map_err(|e| format!("partition table: {e}"))?;
        match table.add_windows(windows).and_then(|()| table.write(disk)) {
            Ok(()) => {
                for w in windows {
                    log::info!(
                        "partition window {:?}: blocks {}..={}",
                        w.label,
                        w.first,
                        w.last
                    );
                }
            }
            Err(e) => log::warn!("no partition windows: {e}"),
        }
    }
    log::info!(
        "starting the image's boot sector (drive {:#04x})",
        disk.drive
    );
    launch(
        disk,
        &Hook {
            disk_mode: true,
            geometry: (255, 63),
            floppy: 0,
            read_only: false,
            drive: disk.drive,
            first_sector: disk_offset / 512,
            sectors: size / 512,
            base_sectors: size / 512,
            spec: [0; 0x13],
            swap: false,
            image_len: 512,
            load_seg: 0x07c0,
            overlay: None,
        },
    )
}

struct Hook<'a> {
    /// Hard disk (or diskette) emulation, else a CD-ROM.
    disk_mode: bool,
    /// Disk mode: heads and sectors per track.
    geometry: (u32, u32),
    /// Disk mode: an El Torito diskette's type (INT 13h AH=08h BL), 0 for
    /// a hard disk.
    floppy: u8,
    /// Disk mode: writes fail (write-protected).
    read_only: bool,
    /// The emulated drive's number.
    drive: u8,
    /// The image on the stick, in 512-byte sectors.
    first_sector: u64,
    /// The image's size in its own sectors (2048 bytes for a CD).
    sectors: u64,
    /// Original (backed-by-disk) sector count; virtual sectors at or above
    /// this are zero-filled before applying the overlay.
    base_sectors: u64,
    spec: [u8; 0x13],
    swap: bool,
    /// Bytes staged at `STAGING`, copied to `load_seg`:0.
    image_len: u16,
    load_seg: u16,
    /// Replacement CD sectors.
    overlay: Option<&'a Overlay>,
}

/// Installs the INT 13h hook at the top of conventional memory and starts
/// the staged boot code (never returns on success).
fn launch(disk: &mut BiosDisk, h: &Hook<'_>) -> Result<(), String> {
    let hs = sym!(__hook_start);
    let size = sym!(__hook_end) - hs;
    // The overlay follows the hook: sector numbers, then contents.
    let n = h.overlay.map_or(0, |o| o.sectors.len());
    let table = (4 * n).next_multiple_of(16);
    let total = size.next_multiple_of(16) + table + 2048 * n;
    let kb: u16 = bios::peek_u16(0x413);
    let need_kb = u16::try_from(total.div_ceil(1024))
        .map_err(|_| String::from("no conventional memory left for the drive emulation"))?;
    let new_kb = if kb <= 640 {
        kb.checked_sub(need_kb)
    } else {
        None
    }
    .ok_or_else(|| String::from("no conventional memory left for the drive emulation"))?;
    let base = usize::from(new_kb) * 1024;
    if base < HOOK_FLOOR || base <= hs + 0x1000 {
        return Err("no conventional memory left for the drive emulation".into());
    }
    let old_int13: u32 = bios::peek(0x13 * 4);
    let vec_addr = usize::from(LAUNCH_VECTOR) * 4;
    let old_launch_vec: u32 = bios::peek(vec_addr);
    bios::poke_u16(0x413, new_kb);
    // SAFETY: copies our own linked hook block to free low memory.
    unsafe { core::ptr::copy_nonoverlapping(hs as *const u8, base as *mut u8, size) };
    let seg = ((base - hs) / 16) as u16;
    let at = |sym: usize| base + (sym - hs);
    bios::poke::<u32>(at(sym!(hook_old13)), old_int13);
    bios::poke::<u8>(at(sym!(hook_mode)), u8::from(h.disk_mode));
    bios::poke::<u8>(at(sym!(hook_cd)), h.drive);
    bios::poke::<u8>(at(sym!(hook_disk)), disk.drive);
    bios::poke::<u8>(at(sym!(hook_swap_a)), if h.swap { 0x80 } else { 0 });
    bios::poke::<u8>(at(sym!(hook_swap_b)), if h.swap { 0x81 } else { 0 });
    bios::poke::<u64>(at(sym!(hook_iso_lba)), h.first_sector);
    bios::poke::<u64>(at(sym!(hook_iso_sectors)), h.sectors);
    bios::poke::<u64>(at(sym!(hook_base_sectors)), h.base_sectors);
    let (heads, spt) = h.geometry;
    let cyls = (h.sectors / u64::from(heads * spt)).max(1);
    let max_cyl = (cyls.min(1024) - 1) as u16;
    bios::poke::<u32>(at(sym!(hook_cyls)), cyls.min(u64::from(u32::MAX)) as u32);
    bios::poke::<u16>(
        at(sym!(hook_geom_cx)),
        ((max_cyl & 0xff) << 8) | ((max_cyl >> 2) & 0xc0) | (spt as u16 & 0x3f),
    );
    bios::poke::<u32>(at(sym!(hook_heads)), heads);
    bios::poke::<u32>(at(sym!(hook_spt)), spt);
    bios::poke::<u8>(at(sym!(hook_floppy)), h.floppy);
    bios::poke::<u8>(at(sym!(hook_ro)), u8::from(h.read_only));
    // The diskette count from the equipment word (the emulated diskette
    // makes one at least), else the hard disk count.
    let equipment = bios::peek_u16(0x410);
    let ndrives = if h.floppy == 0 {
        bios::peek::<u8>(0x475)
    } else if equipment & 1 != 0 {
        ((equipment >> 6) & 3) as u8 + 1
    } else {
        1
    };
    bios::poke::<u8>(at(sym!(hook_ndrives)), ndrives);
    if let Some(o) = h.overlay {
        let ovl = base + size.next_multiple_of(16);
        for (i, (&s, data)) in o.sectors.iter().enumerate() {
            bios::poke::<u32>(ovl + 4 * i, s as u32);
            bios::copy_to_low(ovl + table + 2048 * i, data);
        }
        bios::poke::<u16>(at(sym!(hook_ovl_count)), n as u16);
        bios::poke::<u16>(at(sym!(hook_ovl_seg)), (ovl / 16) as u16);
        bios::poke::<u16>(at(sym!(hook_ovl_data)), ((ovl + table) / 16) as u16);
        log::debug!("overlay: {n} sector(s) at {ovl:#x}");
    }
    bios::copy_to_low(at(sym!(hook_spec)), &h.spec);
    bios::poke::<u16>(at(sym!(hook_img_seg)), (STAGING >> 4) as u16);
    bios::poke::<u16>(at(sym!(hook_img_len)), h.image_len);
    bios::poke::<u16>(at(sym!(hook_load_seg)), h.load_seg);
    let (jseg, joff) = if h.load_seg == 0x07c0 {
        (0u16, 0x7c00u16)
    } else {
        (h.load_seg, 0)
    };
    bios::poke::<u16>(at(sym!(hook_jmp_seg)), jseg);
    bios::poke::<u16>(at(sym!(hook_jmp_off)), joff);
    bios::poke::<u32>(at(sym!(hook_saved_vec)), old_launch_vec);
    bios::poke::<u16>(at(sym!(hook_vec_no)), u16::from(LAUNCH_VECTOR));
    let far = |off: usize| (u32::from(seg) << 16) | off as u32;
    bios::poke::<u32>(vec_addr, far(sym!(hook_launch)));
    if h.floppy != 0 {
        // A diskette drive installed (equipment word bit 0).
        bios::poke_u16(0x410, equipment | 1);
    }
    log::debug!(
        "{} {:#04x} emulation at {seg:04x}:0000 ({size} bytes, {kb} -> {new_kb} KiB), image at LBA {}",
        match (h.disk_mode, h.floppy) {
            (false, _) => "CD-ROM",
            (true, 0) => "hard disk",
            (true, _) => "diskette",
        },
        h.drive,
        h.first_sector
    );
    crate::journal::flush();
    // Our own disk I/O ends here: from now on INT 13h goes through the
    // hook, which may remap drive numbers (the journal would land on the
    // other disk).
    bios::poke::<u32>(0x13 * 4, far(sym!(hook_int13)));

    // 4. Go: copy the image to its load segment and jump (never returns).
    bios::int(LAUNCH_VECTOR, &mut Regs::default());
    // If the boot image returned, restore INT 13h and BDA before any further
    // disk I/O (such as journal::flush).
    bios::poke::<u32>(0x13 * 4, old_int13);
    bios::poke::<u32>(vec_addr, old_launch_vec);
    bios::poke_u16(0x413, kb);
    bios::poke_u16(0x410, equipment);
    Err(String::from("the boot image returned"))
}
