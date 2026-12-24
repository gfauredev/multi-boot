//! Test payload booted by multiboot in CI. It checks that its own medium
//! looks like what it was booted from: a CD (ISO 9660 at sector 16), or a
//! disk image (512-byte whole-disk device with the marker `MBDISK41` at
//! LBA 41, see nix/test-isos.nix); started as a `.efi` file (no medium), it
//! reports the file path it was given. On a CD it also prints the kernel
//! line of `/mbtest.cfg` (the persistence overlay patches it), and on the
//! stick it looks for a persistence partition window (a GPT entry named
//! `mb-window:persistence` with an ext2 file system). Prints a marker on the
//! console, then powers off.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use mb_armefi as _;
use uefi::boot::{self, OpenProtocolAttributes, OpenProtocolParams};
use uefi::prelude::*;
use uefi::println;
use uefi::proto::device_path::DevicePath;
use uefi::proto::loaded_image::LoadedImage;
use uefi::proto::media::block::BlockIO;
use uefi::runtime::ResetType;

/// The text of the last file-path node of a device path.
fn file_path_text(dp: &DevicePath) -> Option<alloc::string::String> {
    let mut text = None;
    for n in dp.node_iter() {
        let d = n.data();
        if n.device_type() == uefi::proto::device_path::DeviceType::MEDIA && n.sub_type().0 == 4 {
            let u: alloc::vec::Vec<u16> = d
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&c| c != 0)
                .collect();
            text = Some(alloc::string::String::from_utf16_lossy(&u));
        }
    }
    text
}

fn check() -> Result<(), &'static str> {
    let li = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle())
        .map_err(|_| "LoadedImage")?;
    let file = li.file_path().and_then(file_path_text);
    // Find the whole medium: a 2048-byte, non-partition BlockIo with ISO 9660.
    for h in boot::find_handles::<BlockIO>().map_err(|_| "handles")? {
        // SAFETY: GET_PROTOCOL, read only.
        let Ok(mut bio) = (unsafe {
            boot::open_protocol::<BlockIO>(
                OpenProtocolParams {
                    handle: h,
                    agent: boot::image_handle(),
                    controller: None,
                },
                OpenProtocolAttributes::GetProtocol,
            )
        }) else {
            continue;
        };
        let m = bio.media();
        if m.is_logical_partition() {
            continue;
        }
        let id = m.media_id();
        if m.block_size() == 512 {
            let mut buf = vec![0u8; 512];
            if bio.read_blocks(id, 41, &mut buf).is_ok() && &buf[..8] == b"MBDISK41" {
                println!("MB-PAYLOAD medium: disk image (512-byte blocks)");
                return Ok(());
            }
            continue;
        }
        if m.block_size() != 2048 {
            continue;
        }
        let mut buf = vec![0u8; 2048];
        if bio.read_blocks(id, 16, &mut buf).is_ok() && &buf[1..6] == b"CD001" {
            let label = core::str::from_utf8(&buf[40..72]).unwrap_or("?").trim_end();
            println!("MB-PAYLOAD medium: 2048-byte blocks, ISO label {label}");
            if let Some(line) = cfg_line(&mut bio, &buf) {
                println!("MB-PAYLOAD cfg: {line}");
            }
            persistence();
            return Ok(());
        }
    }
    if let Some(f) = file.filter(|f| f.to_ascii_lowercase().ends_with(".efi")) {
        println!("MB-PAYLOAD-FILE {f}");
        return Ok(());
    }
    Err("no CD medium visible")
}

/// A directory record's extent and size.
fn extent(rec: &[u8]) -> (u64, usize) {
    let lba = u32::from_le_bytes([rec[2], rec[3], rec[4], rec[5]]);
    let len = u32::from_le_bytes([rec[10], rec[11], rec[12], rec[13]]);
    (u64::from(lba), len as usize)
}

fn read(bio: &mut BlockIO, lba: u64, len: usize, bs: usize) -> Option<alloc::vec::Vec<u8>> {
    let mut buf = vec![0u8; len.div_ceil(bs).max(1) * bs];
    bio.read_blocks(bio.media().media_id(), lba, &mut buf)
        .ok()?;
    buf.truncate(len);
    Some(buf)
}

/// The first `linux` line of `/MBTEST.CFG` (primary volume descriptor).
fn cfg_line(bio: &mut BlockIO, pvd: &[u8]) -> Option<alloc::string::String> {
    let (lba, len) = extent(&pvd[156..190]);
    let dir = read(bio, lba, len.min(1 << 16), 2048)?;
    let mut i = 0;
    while i < dir.len() {
        let n = dir[i] as usize;
        if n == 0 {
            i = (i / 2048 + 1) * 2048;
            continue;
        }
        let rec = dir.get(i..i + n)?;
        let id_len = rec[32] as usize;
        if rec.get(33..33 + id_len)?.starts_with(b"MBTEST.CFG") {
            let (lba, len) = extent(rec);
            let data = read(bio, lba, len.min(1 << 16), 2048)?;
            let text = core::str::from_utf8(&data).ok()?;
            return text
                .lines()
                .find(|l| l.trim_start().starts_with("linux"))
                .map(|l| l.trim().into());
        }
        i += n;
    }
    None
}

/// Prints the persistence window of the stick, if any: a GPT entry named
/// "persistence" whose ext2 file system has a label.
fn persistence() {
    let Ok(handles) = boot::find_handles::<BlockIO>() else {
        return;
    };
    for h in handles {
        // SAFETY: GET_PROTOCOL, read only.
        let Ok(mut bio) = (unsafe {
            boot::open_protocol::<BlockIO>(
                OpenProtocolParams {
                    handle: h,
                    agent: boot::image_handle(),
                    controller: None,
                },
                OpenProtocolAttributes::GetProtocol,
            )
        }) else {
            continue;
        };
        let m = bio.media();
        if m.is_logical_partition() || m.block_size() != 512 {
            continue;
        }
        let Some(hdr) = read(&mut bio, 1, 512, 512) else {
            continue;
        };
        if &hdr[..8] != b"EFI PART" {
            continue;
        }
        let u32_at = |b: &[u8], o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let u64_at =
            |b: &[u8], o: usize| u64::from(u32_at(b, o)) | (u64::from(u32_at(b, o + 4)) << 32);
        let (start, count, size) = (u64_at(&hdr, 72), u32_at(&hdr, 80), u32_at(&hdr, 84));
        let Some(entries) = read(&mut bio, start, (count * size) as usize, 512) else {
            continue;
        };
        for e in entries.chunks_exact(size as usize) {
            let name: alloc::vec::Vec<u16> = e[56..128]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&c| c != 0)
                .collect();
            if !alloc::string::String::from_utf16_lossy(&name).ends_with(":persistence") {
                continue;
            }
            let first = u64_at(e, 32);
            let Some(sb) = read(&mut bio, first + 2, 1024, 512) else {
                continue;
            };
            if sb[56..58] != [0x53, 0xEF] {
                println!("MB-PAYLOAD persistence window without ext2");
                continue;
            }
            let label = core::str::from_utf8(&sb[120..136])
                .unwrap_or("?")
                .trim_end_matches('\0');
            println!("MB-PAYLOAD persistence window: ext2 label {label}");
        }
    }
}

/// Initialized writable data, so the image has a real `.data` section: an
/// empty one (no raw data, pointer 0) is rejected by shim's PE loader
/// ("section inside image headers"), unlike real-world loaders.
static RUNS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0x6d62_7031);

#[entry]
fn main() -> Status {
    RUNS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if uefi::helpers::init().is_err() {
        return Status::ABORTED;
    }
    match check() {
        Ok(()) => println!("MB-PAYLOAD-OK"),
        Err(e) => println!("MB-PAYLOAD-FAIL {e}"),
    }
    boot::stall(core::time::Duration::from_millis(200));
    uefi::runtime::reset(ResetType::SHUTDOWN, Status::SUCCESS, None);
    Status::SUCCESS
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    uefi::println!("MB-PAYLOAD-FAIL panic: {info}");
    loop {
        uefi::boot::stall(core::time::Duration::from_secs(1));
    }
}
