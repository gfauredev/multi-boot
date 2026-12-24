//! multiboot for legacy BIOS: boots ISO images from the exFAT data
//! partition through their El Torito BIOS boot image, with the ISO
//! presented as a CD-ROM drive (INT 13h) and, for the booted OS, as a
//! partition window.
//!
//! Boot path: MBR code (stage 1, `asm.rs`) loads this program from the
//! sectors before the first partition; it switches to 32-bit protected mode
//! (one loader for 32-bit and 64-bit CPUs) and calls the BIOS through a
//! real-mode trampoline.
#![no_std]
#![no_main]

extern crate alloc;

mod asm;
mod bios;
mod boot;
mod disk;
mod heap;
#[macro_use]
mod journal;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use mb_blockdev::{BlockDevice, Slice};
use mb_config::Config;
use mb_config::menu::{Action, Key, Menu};
use mb_fs::DataFs;
use mb_gpt::Table;

use crate::bios::Regs;
use crate::disk::BiosDisk;

const HEAP_START: usize = 0x10_0000;
const HEAP_SIZE: usize = 24 << 20;

#[unsafe(no_mangle)]
pub extern "C" fn bios_main(drive: u32) -> ! {
    bios::serial_init();
    // SAFETY: the heap range is RAM above 1 MiB on any machine that can
    // boot an ISO; nothing else uses it.
    unsafe { heap::init(HEAP_START, HEAP_SIZE) };
    journal::init();
    if let Err(e) = run(drive as u8) {
        log::error!("{e}");
        journal::flush();
    }
    println!("press any key to try the next boot device");
    wait_key();
    // INT 18h: boot failure, the BIOS tries the next device.
    bios::int(0x18, &mut Regs::default());
    loop {
        bios::sleep_us(1_000_000);
    }
}

/// Set when a boot starts (the INT 13h hook and the table windows may be
/// in place from then on): a panic must not hand the machine to the next
/// boot device.
pub static BOOT_STARTED: AtomicBool = AtomicBool::new(false);
static PANICKING: AtomicBool = AtomicBool::new(false);

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    if !PANICKING.swap(true, Ordering::Relaxed) {
        log::error!("panic: {info}");
        journal::flush();
        if !BOOT_STARTED.load(Ordering::Relaxed) {
            // Startup or the menu (a damaged image, say): let the BIOS try
            // the next boot device, as on other errors.
            println!(
                "multiboot stopped on an internal error (logged in /multiboot/log.txt); \
                 trying the next boot device in 10 s"
            );
            bios::sleep_us(10_000_000);
            bios::int(0x18, &mut Regs::default());
        }
        println!("multiboot stopped on an internal error: restart the machine");
    }
    loop {
        bios::sleep_us(1_000_000);
    }
}

fn wait_key() -> (u8, u8) {
    loop {
        if let Some(k) = bios::key() {
            return k;
        }
        bios::sleep_us(50_000);
    }
}

struct Image {
    path: String,
    label: String,
    disk_offset: Option<u64>,
    size: u64,
    entry: Option<mb_iso::BootEntry>,
    /// A disk image: its partitions, for the windows.
    disk_image: Option<mb_image::DiskInfo>,
    why_not: Option<String>,
}

fn run(drive: u8) -> Result<(), String> {
    log::info!("multiboot {} (BIOS)", env!("CARGO_PKG_VERSION"));
    let mut disk = BiosDisk::open(drive)?;
    log::info!(
        "boot disk {drive:#04x}: {} MiB, {}-byte sectors",
        disk.size() >> 20,
        disk.block_size()
    );
    let ram: u64 = bios::e820()
        .iter()
        .filter(|e| e.2 == 1)
        .fold(0u64, |acc, e| acc.saturating_add(e.1));
    log::debug!(
        "memory: {} MiB usable (E820), {} KiB conventional",
        ram >> 20,
        bios::peek_u16(0x413)
    );
    match Table::read(&mut disk) {
        Ok(mut t) => {
            let n = t.remove_windows();
            let unparked = t.park_esp(false);
            if (n > 0 || unparked || t.damaged()) && t.write(&mut disk).is_ok() {
                if n > 0 {
                    log::info!("removed {n} stale partition window(s)");
                }
                if unparked {
                    log::info!("ESP type restored (parked for the last Windows Setup)");
                }
            }
        }
        Err(e) => log::warn!("partition table: {e}"),
    }
    let table = Table::read(&mut disk).map_err(|e| format!("partition table: {e}"))?;
    log::debug!("{} partition table", table.kind_name());
    let bsz = u64::from(disk.block_size());
    let data = table
        .data_candidates()
        .into_iter()
        .map(|p| (p.first_lba * bsz, p.blocks * bsz))
        .find(|&d| open_data(&mut disk, d).is_ok())
        .ok_or("no exFAT or FAT32 data partition on the boot disk")?;
    let journal_disk = disk.clone();
    let mut fs = open_data(&mut disk, data)?;
    log::info!(
        "data partition: byte {} + {} MiB, {} {:?}",
        data.0,
        data.1 >> 20,
        fs.kind(),
        fs.label()
    );
    let cfg = load_config(&mut fs);
    journal::set_echo_debug(cfg.verbose);
    if cfg.log
        && let Err(e) = journal::attach(&mut fs, &journal_disk, data.0)
    {
        log::warn!("no persistent boot log: {e}");
    }
    log::debug!("config: {}", cfg.to_json().replace('\n', " "));
    match mb_image::windows::cleanup(&mut fs) {
        Ok(v) if !v.is_empty() => log::info!("removed the last Windows boot's {}", v.join(", ")),
        Ok(_) => {}
        Err(e) => log::warn!("Windows answer file cleanup: {e}"),
    }
    let mut images = Vec::new();
    for found in mb_image::scan::scan(&mut fs, &cfg) {
        let facts = mb_image::scan::facts(&mut fs, &found, data.0);
        let mut img = Image {
            path: found.path.clone(),
            label: String::new(),
            disk_offset: facts.disk_offset,
            size: facts.size,
            entry: None,
            disk_image: None,
            why_not: None,
        };
        img.label = facts.label();
        match &facts.content {
            Ok(mb_image::Content::Iso(iso)) => {
                // A no-emulation image, else a floppy one (FreeDOS's
                // legacy CD, older tools).
                let bios = |floppy: bool| {
                    iso.boot_entries.iter().find(|e| {
                        if floppy {
                            e.bios_floppy().is_some()
                        } else {
                            e.is_bios_no_emulation()
                        }
                    })
                };
                img.entry = bios(false).or_else(|| bios(true)).cloned();
                if img.entry.is_none() {
                    img.why_not =
                        Some("no El Torito BIOS boot image (no-emulation or diskette)".into());
                }
            }
            Ok(mb_image::Content::Disk(d)) => {
                if !d.bios_bootable {
                    img.why_not = Some("disk image without BIOS boot code (UEFI only?)".into());
                }
                img.disk_image = Some(d.clone());
            }
            Ok(mb_image::Content::Efi(_)) => {
                img.why_not = Some("UEFI application (needs UEFI firmware)".into());
            }
            Err(e) => img.why_not = Some(e.clone()),
        }
        if img.why_not.is_none() && facts.disk_offset.is_none() {
            img.why_not = Some("not contiguous on the disk".into());
        }
        log::debug!(
            "image {}: {:?} offset {:?}: {}",
            img.path,
            img.label,
            img.disk_offset,
            img.why_not.as_deref().unwrap_or("bootable")
        );
        images.push(img);
    }
    drop(fs);
    log::info!("{} image(s) found", images.len());
    journal::flush();
    let mut auto = true;
    loop {
        let Some(i) = choose(&images, &cfg, auto) else {
            return Err("no image chosen".into());
        };
        auto = false;
        let img = &images[i];
        if let Some(w) = &img.why_not {
            log::error!("{}: not bootable in BIOS mode: {w}", img.path);
        } else {
            let window = cfg.partition_window
                && cfg
                    .image(&img.path)
                    .and_then(|c| c.handoff)
                    .is_none_or(|h| h == mb_config::HandoffId::PartitionWindow);
            let nonce = u64::from(bios::peek::<u32>(0x46c)) ^ (data.0 << 8);
            if let Some(d) = &img.disk_image {
                let off = img.disk_offset.unwrap_or(0);
                let windows = if window {
                    match mb_image::disk_windows(d, off, img.size, disk.block_size(), nonce) {
                        Ok(w) => w,
                        Err(e) => {
                            log::warn!("no partition windows: {e}");
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };
                if let Err(e) = boot::boot_disk(&mut disk, &img.path, off, img.size, &windows) {
                    log::error!("{}: boot failed: {e}", img.path);
                }
                journal::flush();
                println!("press any key to return to the menu");
                wait_key();
                continue;
            }
            let file = cfg.image(&img.path).and_then(|c| c.persistence.as_deref());
            let persistence = match file {
                Some(f) if window => {
                    boot::persistence_of(&mut disk, data, f, img.disk_offset.unwrap_or(0), img.size)
                }
                Some(f) => {
                    log::warn!("persistence {f}: needs the partition-window handoff");
                    None
                }
                None => None,
            };
            // Images that need kernel arguments to find themselves on the
            // partition window (none with persistence: it has its own).
            let quirk = if window && persistence.is_none() {
                boot::quirk_of(&mut disk, img.disk_offset.unwrap_or(0), img.size)
            } else {
                None
            };
            let target = boot::Target {
                path: &img.path,
                label: &img.label,
                disk_offset: img.disk_offset.unwrap_or(0),
                size: img.size,
                entry: img.entry.as_ref().unwrap(),
                persistence: persistence.as_ref(),
                quirk: quirk.as_ref(),
            };
            let windows = cfg.windows_setup.then_some(data);
            if let Err(e) = boot::boot(&mut disk, &target, window, windows, nonce) {
                log::error!("{}: boot failed: {e}", img.path);
            }
        }
        journal::flush();
        println!("press any key to return to the menu");
        wait_key();
    }
}

pub(crate) fn open_data(
    disk: &mut BiosDisk,
    data: (u64, u64),
) -> Result<DataFs<Slice<&mut BiosDisk>>, String> {
    let bsz = u64::from(disk.block_size());
    let slice = Slice::new(disk, data.0 / bsz, data.1 / bsz).map_err(|e| format!("{e}"))?;
    DataFs::open(slice).map_err(|e| format!("data partition: {e}"))
}

fn load_config<D: BlockDevice>(fs: &mut DataFs<D>) -> Config {
    let Ok(node) = fs.lookup(mb_config::CONFIG_PATH) else {
        return Config::default();
    };
    if node.data_length > mb_config::MAX_CONFIG_BYTES {
        log::warn!(
            "ignoring {}: too large ({} bytes)",
            mb_config::CONFIG_PATH,
            node.data_length
        );
        return Config::default();
    }
    match fs.read_to_vec(&node) {
        Ok(b) => Config::from_json(&b).unwrap_or_else(|e| {
            log::warn!("ignoring {}: {}", mb_config::CONFIG_PATH, e.0);
            Config::default()
        }),
        Err(e) => {
            log::warn!("cannot read config: {e}");
            Config::default()
        }
    }
}

/// Shows the images listed, around the selected one.
fn draw(images: &[Image], menu: &Menu) {
    println!();
    println!("multiboot (BIOS): choose an image (Up/Down, Enter; type to search)");
    if !menu.query().is_empty() {
        println!(
            "search: {}_  ({} of {}; Esc: all)",
            menu.query(),
            menu.matches(),
            images.len()
        );
    }
    // Lines are left for the text above, the countdown and long names.
    for &i in menu.visible(bios::ROWS - 7) {
        let img = &images[i];
        let mark = if menu.selected() == Some(i) { '>' } else { ' ' };
        let note = img
            .why_not
            .as_deref()
            .map(|w| alloc::format!("  ({w})"))
            .unwrap_or_default();
        println!("{mark} {}{note}", img.path);
    }
}

/// Text menu: arrows, Enter and search; boots the default after the timeout,
/// if one is configured.
fn choose(images: &[Image], cfg: &Config, auto: bool) -> Option<usize> {
    if images.is_empty() {
        log::warn!("no images found on the data partition");
        journal::flush();
        return None;
    }
    let start = cfg.menu_start(images.iter().map(|i| i.path.as_str()));
    let mut menu = Menu::new(images.iter().map(|i| i.path.as_str()), start.selected);
    let mut countdown = start.timeout.filter(|_| auto);
    if countdown == Some(0) {
        log::info!("booting {} (timeout 0)", images[start.selected].path);
        return Some(start.selected);
    }
    draw(images, &menu);
    if start.default_missing {
        log::warn!(
            "default image {} not found: choose an image",
            cfg.default.as_deref().unwrap_or_default()
        );
        journal::flush();
    }
    let mut ticks = 0u32;
    loop {
        let mut pressed = false;
        // Every key waiting: typing may be faster than this loop.
        while let Some((scan, ascii)) = bios::key() {
            countdown = None;
            let key = match (scan, ascii) {
                (_, b'\r') => Key::Enter,
                (_, 0x08) | (0x53, 0 | 0xe0) => Key::Erase,
                (_, 0x1b) => Key::Escape,
                (0x48, 0 | 0xe0) => Key::Up,
                (0x50, 0 | 0xe0) => Key::Down,
                (_, b' '..=b'~') => Key::Char(ascii.into()),
                _ => continue,
            };
            // Escape leads nowhere from here: the menu stays.
            if let Action::Boot(i) = menu.press(key) {
                log::info!("selected {}", images[i].path);
                return Some(i);
            }
            pressed = true;
        }
        if pressed {
            bios::clear();
            draw(images, &menu);
        }
        bios::sleep_us(100_000);
        if let Some(s) = countdown {
            ticks += 1;
            if ticks.is_multiple_of(10) {
                let left = s.saturating_sub(1);
                countdown = Some(left);
                print!("\rbooting {} in {left} s ", images[start.selected].path);
                if left == 0 {
                    println!();
                    log::info!("timeout: booting {}", images[start.selected].path);
                    return Some(start.selected);
                }
            }
        }
    }
}
