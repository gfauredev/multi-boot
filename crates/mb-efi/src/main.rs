//! multiboot UEFI application: lists images on the exFAT data partition of
//! the disk it was started from and boots the selected one "as if booted
//! directly", see docs/PLAN.md.
#![no_std]
#![no_main]
#![allow(missing_debug_implementations)]

extern crate alloc;

/// Text on the console (see `console`), as `uefi::print!`.
macro_rules! print {
    ($($arg:tt)*) => ($crate::console::_print(format_args!($($arg)*)));
}
/// Text on the console (see `console`), as `uefi::println!`.
macro_rules! println {
    () => ($crate::console::_print(format_args!("\n")));
    ($($arg:tt)*) => ($crate::console::_print(format_args!("{}\n", format_args!($($arg)*))));
}

mod boot;
mod console;
mod disk;
mod dpath;
mod handoff;
mod journal;
mod menu;
mod order;
mod report;
mod secureboot;
mod vblk;

// Header and start-up code of the 32-bit ARM build (empty for the others).
use mb_armefi as _;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use mb_blockdev::{BlockDevice, Slice};
use mb_config::Config;
use mb_fs::DataFs;
use mb_gpt::Table;
use mb_image::{EnvFacts, ImageFacts};
use uefi::boot::{self as bs, MemoryType};
use uefi::mem::memory_map::MemoryMap;
use uefi::prelude::*;
use uefi::proto::device_path::DevicePath;
use uefi::proto::loaded_image::LoadedImage;
use uefi::proto::media::block::BlockIO;

use crate::disk::UefiDisk;

/// Everything gathered at startup.
pub struct Ctx {
    pub disk: UefiDisk,
    /// Byte range of the data partition on the disk.
    pub data: (u64, u64),
    pub cfg: Config,
    pub env: EnvFacts,
    pub images: Vec<Entry>,
}

pub struct Entry {
    pub found: mb_image::scan::Found,
    pub facts: ImageFacts,
    pub plan: Result<mb_image::BootPlan, mb_image::NotBootable>,
}

#[cfg(target_arch = "x86_64")]
pub const ARCH: &str = "x86_64";
#[cfg(target_arch = "aarch64")]
pub const ARCH: &str = "aarch64";
#[cfg(target_arch = "x86")]
pub const ARCH: &str = "ia32";
#[cfg(target_arch = "arm")]
pub const ARCH: &str = "arm";

/// PE machine type of this build, which `.efi` images must match.
#[cfg(target_arch = "x86_64")]
const EFI_MACHINE: u16 = mb_image::content::MACHINE_X64;
#[cfg(target_arch = "aarch64")]
const EFI_MACHINE: u16 = mb_image::content::MACHINE_AA64;
#[cfg(target_arch = "x86")]
const EFI_MACHINE: u16 = mb_image::content::MACHINE_IA32;
#[cfg(target_arch = "arm")]
const EFI_MACHINE: u16 = mb_image::content::MACHINE_ARM;

#[entry]
fn main() -> Status {
    if uefi::helpers::init().is_err() {
        return Status::ABORTED;
    }
    journal::init();
    console::init(None);
    let _ = bs::set_watchdog_timer(0, 0x10000, None);
    log::info!("multiboot {} ({ARCH})", env!("CARGO_PKG_VERSION"));
    report::log_environment();
    log::debug!(
        "started by shim: {}; SBAT: {}",
        secureboot::shim_present(),
        core::str::from_utf8(secureboot::sbat())
            .unwrap_or("?")
            .trim_end()
            .replace('\n', " | ")
    );
    let status = match run() {
        Ok(()) => Status::SUCCESS,
        Err(e) => {
            log::error!("{e}");
            journal::flush();
            println!("press any key to return to the firmware");
            menu::wait_key();
            Status::ABORTED
        }
    };
    log::info!("returning to the firmware");
    journal::flush();
    console::release();
    status
}

/// Set when a boot starts: from then on, protocols this image installed
/// (virtual disks) or moved (the block device order) may be in use by the
/// loader, so a panic must not unload the image.
pub static BOOT_STARTED: AtomicBool = AtomicBool::new(false);
static PANICKING: AtomicBool = AtomicBool::new(false);

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    if !PANICKING.swap(true, Ordering::Relaxed) {
        log::error!("panic: {info}");
        journal::flush();
        if !BOOT_STARTED.load(Ordering::Relaxed) {
            // Startup or the menu (a damaged image, say): give the
            // firmware back, so it can boot something else.
            println!(
                "multiboot stopped on an internal error (logged in /multiboot/log.txt); \
                 returning to the firmware in 10 s"
            );
            bs::stall(core::time::Duration::from_secs(10));
            // SAFETY: nothing this image installed is in use (no boot was
            // started) and it owns no exit data.
            let _ = unsafe {
                bs::exit(
                    bs::image_handle(),
                    Status::ABORTED,
                    0,
                    core::ptr::null_mut(),
                )
            };
        }
        println!("multiboot stopped on an internal error: restart the machine");
    }
    loop {
        bs::stall(core::time::Duration::from_secs(1));
    }
}

fn run() -> Result<(), String> {
    let mut ctx = startup()?;
    let mut auto = true;
    loop {
        let Some(i) = menu::choose(&ctx, auto) else {
            return Ok(());
        };
        auto = false;
        let path = ctx.images[i].found.path.clone();
        let result = boot::boot(&mut ctx, i);
        // Back from a loader (which may have changed the display mode).
        if !console::active() {
            console::init(ctx.cfg.text_height);
        }
        match result {
            Ok(()) => log::info!("{path}: loader returned"),
            Err(e) => log::error!("{path}: boot failed: {e}"),
        }
        journal::flush();
        println!("press any key to return to the menu");
        menu::wait_key();
    }
}

/// The whole disk we were loaded from.
fn boot_disk() -> Result<UefiDisk, String> {
    let li = bs::open_protocol_exclusive::<LoadedImage>(bs::image_handle())
        .map_err(|e| format!("LoadedImage: {e:?}"))?;
    let dev = li.device().ok_or("loaded image has no device")?;
    let dp = boot::device_path_of(dev).ok_or("loaded image device has no device path")?;
    let parent = dpath::parent(&dp);
    let mut p: &DevicePath = dpath::as_dp(&parent);
    let h = bs::locate_device_path::<BlockIO>(&mut p).map_err(|e| format!("boot disk: {e:?}"))?;
    UefiDisk::open(h).map_err(|e| format!("boot disk BlockIo: {e:?}"))
}

/// Free RAM usable for a contiguous RAM disk allocation while leaving
/// `RAM_MARGIN` bytes for the booted OS.
fn free_ram() -> Option<u64> {
    let map = bs::memory_map(MemoryType::LOADER_DATA).ok()?;
    let mut total = 0u64;
    let mut largest = 0u64;
    for d in map.entries().filter(|d| d.ty == MemoryType::CONVENTIONAL) {
        let b = d.page_count.saturating_mul(4096);
        total = total.saturating_add(b);
        largest = largest.max(b);
    }
    Some(total.min(largest.saturating_add(mb_image::RAM_MARGIN)))
}

fn startup() -> Result<Ctx, String> {
    let mut disk = boot_disk()?;
    log::info!(
        "boot disk: {} MiB, {}-byte blocks{}: {}",
        disk.size() >> 20,
        disk.block_size(),
        if disk.read_only() { ", read-only" } else { "" },
        report::handle_text(disk.handle)
    );
    match handoff::restore_table(&mut disk) {
        Ok(0) => {}
        Ok(n) => log::info!("removed {n} stale partition window(s)"),
        Err(e) => log::warn!("could not check partition windows: {e}"),
    }
    let table = Table::read(&mut disk).map_err(|e| format!("partition table: {e}"))?;
    match &table {
        Table::Gpt(g, st) => log::debug!("GPT: {st:?}, disk GUID {}", g.disk_guid),
        Table::Mbr(m) => log::debug!("MBR: disk signature {:08x}", m.disk_signature),
    }
    for p in table.parts() {
        log::debug!(
            "  #{} {:?} {:?} type {} LBA {} + {}",
            p.index + 1,
            p.kind,
            p.name,
            p.type_text,
            p.first_lba,
            p.blocks
        );
    }
    let bsz = u64::from(disk.block_size());
    let data = table
        .data_candidates()
        .into_iter()
        .map(|p| (p.first_lba * bsz, p.blocks * bsz))
        .find(|&d| open_data(&mut disk, d).is_ok())
        .ok_or("no exFAT or FAT32 data partition on the boot disk")?;
    let env = EnvFacts {
        disk_block_size: disk.block_size(),
        disk_writable: !disk.read_only(),
        free_ram: free_ram(),
        ram_disk_protocol: handoff::has_ram_disk_protocol(),
        acpi_table_protocol: handoff::has_acpi_table_protocol(),
        efi_machine: Some(EFI_MACHINE),
        free_table_entries: Some(table.free_entries()),
    };
    log::debug!("environment: {env:?}");
    let journal_disk = disk.clone();
    let disk_read_only = disk.read_only();
    let mut fs = open_data(&mut disk, data)?;
    log::debug!(
        "data partition: byte {} + {} MiB, {} {:?}, {}-byte clusters",
        data.0,
        data.1 >> 20,
        fs.kind(),
        fs.label(),
        fs.cluster_size()
    );
    let cfg = load_config(&mut fs);
    journal::set_echo_debug(cfg.verbose);
    if cfg.text_height.is_some() {
        console::init(cfg.text_height);
    }
    if cfg.log {
        if let Err(e) = journal::attach(&mut fs, &journal_disk, data.0) {
            log::warn!("no persistent boot log: {e}");
        }
    } else {
        log::debug!("persistent boot log disabled by the configuration");
    }
    log::debug!("config: {}", cfg.to_json().replace('\n', " "));
    if !disk_read_only {
        match mb_image::windows::cleanup(&mut fs) {
            Ok(v) if !v.is_empty() => {
                log::info!("removed the last Windows boot's {}", v.join(", "))
            }
            Ok(_) => {}
            Err(e) => log::warn!("Windows answer file cleanup: {e}"),
        }
    }
    let mut images = Vec::new();
    for found in mb_image::scan::scan(&mut fs, &cfg) {
        let facts = mb_image::scan::facts(&mut fs, &found, data.0);
        let plan = mb_image::plan(&facts, &env, &cfg);
        log::debug!("image {}: {facts:?}", found.path);
        match &plan {
            Ok(p) => log::debug!("  plan: {}", p.to_string().trim_end().replace('\n', "; ")),
            Err(e) => log::debug!("  not bootable: {}", e.0),
        }
        images.push(Entry { found, facts, plan });
    }
    log::info!("{} image(s) found", images.len());
    journal::flush();
    Ok(Ctx {
        disk,
        data,
        cfg,
        env,
        images,
    })
}

pub fn open_data(
    disk: &mut UefiDisk,
    data: (u64, u64),
) -> Result<DataFs<Slice<&mut UefiDisk>>, String> {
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
