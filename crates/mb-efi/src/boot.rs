//! Booting one image: publish it as a virtual medium, let the firmware bind
//! its drivers, prepare the handoff, then start the image's own loader.
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use mb_blockdev::{BlockDevice, Extent, ExtentMap, RamDevice, ReadAt};
use mb_config::HandoffId;
use mb_image::{Content, Medium};
use uefi::Handle;
use uefi::boot::{self as bs, LoadImageSource, OpenProtocolAttributes, OpenProtocolParams};
use uefi::proto::BootPolicy;
use uefi::proto::device_path::DevicePath;
use uefi::proto::loaded_image::LoadedImage;
use uefi::proto::media::fs::SimpleFileSystem;

use crate::handoff::{self, RamDisk};
use crate::vblk::{Shared, SharedDev, VirtualBlockIo};
use crate::{Ctx, dpath};

#[cfg(target_arch = "x86_64")]
pub const BOOT_FILE: &str = "\\EFI\\BOOT\\BOOTX64.EFI";
#[cfg(target_arch = "aarch64")]
pub const BOOT_FILE: &str = "\\EFI\\BOOT\\BOOTAA64.EFI";
#[cfg(target_arch = "x86")]
pub const BOOT_FILE: &str = "\\EFI\\BOOT\\BOOTIA32.EFI";
#[cfg(target_arch = "arm")]
pub const BOOT_FILE: &str = "\\EFI\\BOOT\\BOOTARM.EFI";

/// Raw memory owned by a [`RamDisk`], viewed as a byte buffer.
struct RawBuf(*mut u8, usize);

impl AsRef<[u8]> for RawBuf {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: the RamDisk outlives every device built on it (dropped last).
        unsafe { core::slice::from_raw_parts(self.0, self.1) }
    }
}
impl AsMut<[u8]> for RawBuf {
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above.
        unsafe { core::slice::from_raw_parts_mut(self.0, self.1) }
    }
}

pub fn device_path_of(h: Handle) -> Option<Vec<u8>> {
    // SAFETY: GET_PROTOCOL, read immediately.
    let sp = unsafe {
        bs::open_protocol::<DevicePath>(
            OpenProtocolParams {
                handle: h,
                agent: bs::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
        .ok()?
    };
    Some(dpath::bytes(&sp))
}

/// Device paths of file systems the firmware mounted below `prefix`.
fn file_systems_under(prefix: &[u8]) -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = bs::find_handles::<SimpleFileSystem>()
        .unwrap_or_default()
        .into_iter()
        .filter_map(device_path_of)
        .filter(|dp| dpath::starts_with(dp, prefix))
        .collect();
    v.sort();
    v
}

fn copy_to_ram(
    disk: &crate::disk::UefiDisk,
    extents: &[Extent],
    size: u64,
    ram: &mut RamDisk,
) -> Result<(), String> {
    let mut src =
        ExtentMap::new(disk.clone(), extents.to_vec(), size, 512).map_err(|e| e.to_string())?;
    let buf = ram.as_mut_slice();
    buf[size as usize..].fill(0);
    const CHUNK: usize = 8 << 20;
    let mut off = 0usize;
    let mut last = usize::MAX;
    while off < size as usize {
        let n = (size as usize - off).min(CHUNK);
        src.read_at(off as u64, &mut buf[off..off + n])
            .map_err(|e| format!("reading image: {e}"))?;
        off += n;
        let pct = off * 100 / size as usize;
        if pct / 5 != last / 5 {
            last = pct;
            print!("\rloading into RAM: {pct:>3}%");
        }
    }
    println!();
    Ok(())
}

/// A UEFI application (`.efi`): read into memory, loaded and started.
fn boot_file(ctx: &mut Ctx, i: usize) -> Result<(), String> {
    let path = ctx.images[i].found.path.clone();
    let node = ctx.images[i].found.node.clone();
    let data = {
        let mut fs = crate::open_data(&mut ctx.disk, ctx.data)?;
        fs.read_to_vec(&node)
            .map_err(|e| format!("reading {path}: {e}"))?
    };
    // The file path the application sees in its LoadedImage (the data
    // partition is not a file system the firmware mounts, so only
    // informational): the boot disk, then the path.
    let disk_dp = device_path_of(ctx.disk.handle).ok_or("boot disk without a device path")?;
    let fdp = dpath::file(&disk_dp, &path.replace('/', "\\"));
    log::info!(
        "loading {path} ({} bytes) as a UEFI application",
        data.len()
    );
    let src = LoadImageSource::FromBuffer {
        buffer: &data,
        file_path: Some(dpath::as_dp(&fdp)),
    };
    let h = bs::load_image(bs::image_handle(), src).map_err(|err| {
        let st = err.status();
        if st == uefi::Status::SECURITY_VIOLATION || st == uefi::Status::ACCESS_DENIED {
            format!(
                "Secure Boot refused {path} ({st:?}): with Secure Boot {}, it must be \
                 signed by a key the firmware (db) or shim (MOK) trusts",
                crate::report::secure_boot()
            )
        } else {
            format!("loading {path} failed ({st:?})")
        }
    })?;
    drop(data);
    log::info!("starting {path}");
    crate::journal::flush();
    crate::console::release();
    bs::start_image(h).map_err(|e| format!("{path} exited with {:?}", e.status()))
}

pub fn boot(ctx: &mut Ctx, i: usize) -> Result<(), String> {
    crate::BOOT_STARTED.store(true, core::sync::atomic::Ordering::Relaxed);
    let e = &ctx.images[i];
    let plan = e.plan.clone().map_err(|e| e.0)?;
    if plan.medium == Medium::File {
        return boot_file(ctx, i);
    }
    let content = e.facts.content.clone()?;
    let (iso, disk_image) = match &content {
        Content::Iso(i) => (Some(i.clone()), None),
        Content::Disk(d) => (None, Some(d.clone())),
        Content::Efi(_) => return Err("UEFI application planned with a medium".into()),
    };
    let label = e.facts.label();
    let size = e.facts.size;
    let path = e.found.path.clone();
    let node = e.found.node.clone();
    let disk_offset = e.facts.disk_offset;
    let extents: Vec<Extent> = {
        let mut fs = crate::open_data(&mut ctx.disk, ctx.data)?;
        fs.extents(&node).map_err(|e| e.to_string())?
    }
    .into_iter()
    .map(|x| Extent {
        disk_offset: x.disk_offset + ctx.data.0,
        ..x
    })
    .collect();
    log::info!(
        "booting {path} [{}]: {:?} medium, handoff {}",
        label,
        plan.medium,
        plan.handoff.name()
    );
    log::debug!("  {size} bytes in {} extent(s): {extents:?}", extents.len());

    // 1. Backing store for the virtual medium.
    let vbs = plan.medium.block_size();
    let mut ram: Option<RamDisk> = None;
    let mut persistence: Option<mb_image::persist::Persistence> = None;
    let base: Box<dyn BlockDevice> = if plan.handoff == HandoffId::RamDisk {
        let mut r = RamDisk::allocate(size).map_err(|e| format!("allocating RAM: {e:?}"))?;
        copy_to_ram(&ctx.disk, &extents, size, &mut r)?;
        let buf = RawBuf(r.base.as_ptr(), r.pages * 4096);
        ram = Some(r);
        Box::new(RamDevice::new(buf, vbs))
    } else {
        let mut map =
            ExtentMap::new(ctx.disk.clone(), extents, size, vbs).map_err(|e| e.to_string())?;
        // Persistence: the boot configuration gets the kernel argument
        // (an overlay on the virtual CD), the file a partition window.
        match persistence_of(ctx, &path, &plan, iso.is_some(), &mut map, size) {
            Some(p) => {
                log::info!(
                    "persistence: {} ({}, {} MiB, label {:?}); kernel argument {:?} added to {}",
                    p.path,
                    p.family.name(),
                    p.len >> 20,
                    p.family.label(),
                    p.family.kernel_args(),
                    p.overlay.patched.join(", ")
                );
                let overlay = p.overlay.clone();
                persistence = Some(p);
                Box::new(mb_image::persist::Overlaid {
                    dev: map,
                    overlay,
                    base_len: size,
                })
            }
            // Images that need kernel arguments to find themselves on the
            // partition window get them the same way.
            None => match quirk_of(&plan, iso.is_some(), &mut map, size) {
                Some((q, overlay)) => {
                    log::info!(
                        "boot quirk: {}: kernel arguments {:?} added to {}",
                        q.name(),
                        q.kernel_args(),
                        overlay.patched.join(", ")
                    );
                    Box::new(mb_image::persist::Overlaid {
                        dev: map,
                        overlay,
                        base_len: size,
                    })
                }
                None => Box::new(map),
            },
        }
    };
    let shared: Shared = Rc::new(RefCell::new(base));

    // 2. Publish it and let the firmware's partition and FAT drivers bind.
    let nonce = bs::get_next_monotonic_count().unwrap_or(0);
    let vdp = dpath::vendor_hw(nonce as u32);
    let main = VirtualBlockIo::install(Box::new(SharedDev(shared.clone())), vdp.clone(), false)
        .map_err(|e| format!("installing virtual device: {e:?}"))?;
    log::debug!(
        "virtual {}-byte-block device: {}",
        vbs,
        crate::report::bytes_text(&vdp)
    );
    main.connect();
    let mut children = Vec::new();
    let mut candidates = file_systems_under(&vdp);
    if let (true, Some(iso)) = (candidates.is_empty() && plan.medium == Medium::Cd, &iso) {
        // The firmware did not expose El Torito images: do it ourselves.
        log::info!("no file system from firmware; creating El Torito children");
        let vsize = shared.borrow().size();
        for (k, entry) in iso.efi_entries().enumerate() {
            let start = entry.byte_offset();
            let len = entry
                .image_len
                .min(vsize.saturating_sub(start))
                .div_ceil(2048)
                * 2048;
            if len == 0 {
                continue;
            }
            let ext = vec![Extent {
                file_offset: 0,
                disk_offset: start,
                len: len.min(vsize - start),
            }];
            let Ok(dev) = ExtentMap::new(SharedDev(shared.clone()), ext, len, 2048) else {
                continue;
            };
            let cdp = dpath::cdrom(&vdp, k as u32 + 1, u64::from(entry.load_rba), len / 2048);
            match VirtualBlockIo::install(Box::new(dev), cdp, true) {
                Ok(c) => {
                    log::debug!("El Torito child {k}: {len} bytes at {start}");
                    c.connect();
                    children.push(c);
                }
                Err(e) => log::warn!("El Torito child: {e:?}"),
            }
        }
        candidates = file_systems_under(&vdp);
    }
    for c in &candidates {
        log::debug!("file system: {}", crate::report::bytes_text(c));
    }
    if candidates.is_empty() {
        return Err("the firmware found no EFI file system on the image".into());
    }

    // Windows boot manager? Windows ignores the partition window, and the
    // overlapping entry confuses Setup's disk logic (it shows the stick
    // with a bogus 16384 PB of free space and cannot pick a system
    // partition), so Windows gets no window.
    let loader = uefi::CString16::try_from(BOOT_FILE).map_err(|_| "file name")?;
    // (ISOs only: the helper attaches an ISO.)
    let loader_image = candidates
        .iter()
        .find_map(|c| crate::secureboot::read_file(c, &loader));
    let windows_loader = iso.is_some()
        && loader_image
            .as_deref()
            .is_some_and(mb_image::windows::is_windows_efi_loader);
    let freebsd_loader = loader_image
        .as_deref()
        .is_some_and(mb_image::freebsd::is_freebsd_efi_loader);
    drop(loader_image);

    // 3. Handoff.
    let mut window = false;
    match plan.handoff {
        HandoffId::PartitionWindow if windows_loader && ctx.cfg.windows_setup => {
            log::info!(
                "Windows boot manager: no partition window (Windows Setup gets the ISO from the answer file's helper)"
            );
        }
        HandoffId::PartitionWindow => {
            let off = disk_offset.ok_or("image is not contiguous")?;
            match &disk_image {
                None => match &persistence {
                    None => {
                        handoff::add_window(&mut ctx.disk, &label, off, size, nonce)
                            .map_err(|e| format!("partition window: {e}"))?;
                        log::info!("partition window added at byte {off}");
                    }
                    Some(p) => {
                        let bs = u64::from(ctx.disk.block_size());
                        let specs = [
                            mb_gpt::WindowSpec::plain(
                                &label,
                                mb_gpt::Guid::window(nonce, b"mbwindow"),
                                off / bs,
                                (off + size).div_ceil(bs) - 1,
                            ),
                            p.window(bs, nonce),
                        ];
                        handoff::add_windows(&mut ctx.disk, &specs)
                            .map_err(|e| format!("partition windows: {e}"))?;
                        log::info!("partition window added at byte {off}");
                        log::info!(
                            "persistence window: blocks {}..={} (writable)",
                            specs[1].first,
                            specs[1].last
                        );
                    }
                },
                Some(d) => {
                    // One window per partition of the image.
                    let specs = mb_image::disk_windows(d, off, size, ctx.disk.block_size(), nonce)?;
                    handoff::add_windows(&mut ctx.disk, &specs)
                        .map_err(|e| format!("partition windows: {e}"))?;
                    for w in &specs {
                        log::info!(
                            "partition window {:?}: blocks {}..={} (type {}, unique {})",
                            w.label,
                            w.first,
                            w.last,
                            w.type_guid,
                            w.unique_guid
                        );
                    }
                }
            }
            window = true;
        }
        HandoffId::RamDisk => {
            let how = ram
                .as_mut()
                .unwrap()
                .publish(plan.medium == Medium::Cd)
                .map_err(|e| format!("RAM disk: {e:?}"))?;
            log::info!("RAM disk published via {how}");
        }
        HandoffId::FirmwareOnly => {}
    }

    // 3b. Windows Setup: a temporary answer file runs our helper, which
    // attaches the ISO as a DVD drive.
    let mut windows = false;
    if windows_loader {
        if !ctx.cfg.windows_setup {
            log::info!("Windows boot manager; answer file disabled by the configuration");
        } else if ctx.disk.read_only() {
            log::warn!("Windows boot manager, but the drive is read-only: no answer file");
        } else {
            let mut fs = crate::open_data(&mut ctx.disk, ctx.data)?;
            match mb_image::windows::prepare(&mut fs, &path, nonce) {
                Ok(merged) => {
                    windows = true;
                    log::info!(
                        "Windows boot manager: wrote {}{} and {} (Setup will attach the ISO)",
                        mb_image::windows::ANSWER_PATH,
                        if merged { " (merged with yours)" } else { "" },
                        mb_image::windows::NOTE_PATH
                    );
                }
                Err(e) => {
                    log::warn!("Windows Setup will not find its files: {e}");
                    println!("warning: {e}");
                }
            }
        }
    }
    // Setup takes the first firmware disk as its system disk when it cannot
    // find its boot device: list the fixed disks before the stick.
    if windows {
        for line in crate::order::fixed_disks_first() {
            log::info!("disk order: {line}");
        }
        // Setup wants a single EFI system partition once it has made its
        // own on the target ("ambiguous system device" otherwise): ours
        // gets another type until the next multiboot start.
        match handoff::park_esp(&mut ctx.disk) {
            Ok(true) => {
                log::info!("Windows boot manager: ESP parked until the next multiboot start")
            }
            Ok(false) => {}
            Err(e) => log::warn!("could not park the ESP: {e}"),
        }
    }

    // 4. Start the image's own loader, as the firmware boot manager would.
    // A FreeBSD loader gets a tunable that lets GEOM accept the window
    // (see mb_image::freebsd); UCS-2, NUL-terminated, alive until it returns.
    let options: Option<Vec<u16>> = (window && freebsd_loader).then(|| {
        mb_image::freebsd::LOADER_OPTIONS
            .encode_utf16()
            .chain([0])
            .collect()
    });
    let mut result = Err(format!("no {BOOT_FILE} found on the image"));
    for c in &candidates {
        if crate::secureboot::shim_present() {
            // Participate in shim's chain (see secureboot.rs); the verdict
            // is informational, LoadImage (shim's, then) decides.
            match crate::secureboot::read_file(c, &loader) {
                Some(img) => match crate::secureboot::shim_verify(&img) {
                    // shim 16 answers UNSUPPORTED for images it would load
                    // anyway (SBAT-less, for one): its LoadImage decides.
                    Some(st) => log::debug!("shim verify of {BOOT_FILE}: {st:?} (informational)"),
                    None => log::debug!("shim verify unavailable"),
                },
                None => log::debug!("cannot read {BOOT_FILE} for shim verification"),
            }
        }
        let fdp = dpath::file(c, BOOT_FILE);
        // ExactMatch: for a file path both policies load the same file, and
        // shim (16+), which replaces LoadImage to verify what its loader
        // starts, rejects BootSelection as unsupported.
        let src = LoadImageSource::FromDevicePath {
            device_path: dpath::as_dp(&fdp),
            boot_policy: BootPolicy::ExactMatch,
        };
        match bs::load_image(bs::image_handle(), src) {
            Ok(h) => {
                if let Some(o) = &options {
                    match bs::open_protocol_exclusive::<LoadedImage>(h) {
                        Ok(mut li) => {
                            // SAFETY: `options` outlives start_image below
                            // and is not changed meanwhile.
                            unsafe { li.set_load_options(o.as_ptr().cast(), (o.len() * 2) as u32) };
                            log::info!(
                                "FreeBSD loader: load options {:?}",
                                mb_image::freebsd::LOADER_OPTIONS
                            );
                        }
                        Err(e) => log::warn!("FreeBSD loader: no load options ({e:?})"),
                    }
                }
                log::info!("starting {BOOT_FILE}");
                // Control may never come back: persist everything now.
                crate::journal::flush();
                crate::console::release();
                result =
                    bs::start_image(h).map_err(|e| format!("loader exited with {:?}", e.status()));
                break;
            }
            Err(err) => {
                let st = err.status();
                log::warn!(
                    "loading {BOOT_FILE} from {}: {st:?}",
                    crate::report::bytes_text(c)
                );
                if st != uefi::Status::NOT_FOUND {
                    result = Err(format!("loading {BOOT_FILE} failed ({st:?})"));
                }
                if st == uefi::Status::SECURITY_VIOLATION || st == uefi::Status::ACCESS_DENIED {
                    result = Err(format!(
                        "Secure Boot refused {BOOT_FILE} ({st:?}): with Secure Boot {}, \
                         the image's loader must be signed by a key the firmware (db) \
                         or shim (MOK) trusts",
                        crate::report::secure_boot()
                    ));
                }
            }
        }
    }

    // 5. The loader returned: undo everything.
    log::debug!("loader finished: {result:?}");
    if windows && let Ok(mut fs) = crate::open_data(&mut ctx.disk, ctx.data) {
        match mb_image::windows::cleanup(&mut fs) {
            Ok(v) => log::debug!("removed {}", v.join(", ")),
            Err(e) => log::warn!("Windows answer file cleanup: {e}"),
        }
    }
    if window || windows {
        match handoff::restore_table(&mut ctx.disk) {
            Ok(n) => log::debug!("removed {n} partition window(s)"),
            Err(e) => log::warn!("could not remove the partition window: {e}"),
        }
    }
    let mut all_uninstalled = true;
    for c in children {
        all_uninstalled &= c.uninstall();
    }
    all_uninstalled &= main.uninstall();
    drop(shared);
    if all_uninstalled {
        drop(ram);
    } else if let Some(r) = ram {
        // Firmware still references the virtual BlockIo backed by `RawBuf`:
        // leak `RamDisk` rather than freeing its pages under it.
        core::mem::forget(r);
    }
    result
}

/// The boot quirk of an ISO booted through a partition window, if any
/// (see `mb_image::quirks`), with its overlay.
fn quirk_of(
    plan: &mb_image::BootPlan,
    is_iso: bool,
    iso: &mut impl ReadAt,
    iso_len: u64,
) -> Option<(mb_image::quirks::Quirk, mb_image::persist::Overlay)> {
    if !is_iso || plan.medium != Medium::Cd || plan.handoff != HandoffId::PartitionWindow {
        return None;
    }
    mb_image::quirks::overlay(iso, iso_len)
        .inspect_err(|e| log::warn!("boot quirks not checked: {e}"))
        .ok()
        .flatten()
}

/// The image's persistence, when configured and usable (else logged).
fn persistence_of(
    ctx: &mut Ctx,
    path: &str,
    plan: &mb_image::BootPlan,
    is_iso: bool,
    iso: &mut impl ReadAt,
    iso_len: u64,
) -> Option<mb_image::persist::Persistence> {
    let file = ctx.cfg.image(path)?.persistence.clone()?;
    if !is_iso || plan.medium != Medium::Cd {
        log::warn!("persistence {file}: only for ISO images");
        return None;
    }
    if plan.handoff != HandoffId::PartitionWindow {
        log::warn!(
            "persistence {file}: needs the partition-window handoff (planned: {})",
            plan.handoff.name()
        );
        return None;
    }
    let data = ctx.data.0;
    let found = crate::open_data(&mut ctx.disk, ctx.data)
        .map_err(|e| e.to_string())
        .and_then(|mut fs| {
            let node = fs.lookup(&file).map_err(|e| e.to_string())?;
            let ext = fs.extents(&node).map_err(|e| e.to_string())?;
            match ext.as_slice() {
                [x] if x.len >= node.data_length => Ok((x.disk_offset + data, node.data_length)),
                _ => Err("not contiguous".into()),
            }
        });
    match mb_image::persist::prepare(&file, found, iso, iso_len) {
        Ok(p) => Some(p),
        Err(e) => {
            log::warn!("persistence not used: {e}");
            None
        }
    }
}
