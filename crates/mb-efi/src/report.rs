//! Environment report written to the boot log at startup: what a bug report
//! from real hardware needs (firmware, machine, Secure Boot state, memory,
//! displays, every block device with its device path, ACPI tables).
//! Everything is logged at debug level (kept in the log file, not shown)
//! except a one-line summary.
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::ffi::c_void;

use uefi::boot::{self as bs, MemoryType, OpenProtocolAttributes, OpenProtocolParams};
use uefi::mem::memory_map::MemoryMap;
use uefi::proto::console::gop::GraphicsOutput;
use uefi::proto::device_path::DevicePath;
use uefi::proto::device_path::text::{AllowShortcuts, DisplayOnly};
use uefi::proto::loaded_image::LoadedImage;
use uefi::proto::media::block::BlockIO;
use uefi::runtime::{self, VariableVendor};
use uefi::table::cfg::ConfigTableEntry;
use uefi::{CStr16, Handle, cstr16, system};

/// Text form of a device path (firmware `DevicePathToText`), or a hex dump.
pub fn dp_text(dp: &DevicePath) -> String {
    match dp.to_string16(DisplayOnly(false), AllowShortcuts(false)) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let mut s = String::from("hex:");
            for b in crate::dpath::bytes(dp) {
                s.push_str(&format!("{b:02x}"));
            }
            s
        }
    }
}

/// Device path text of a handle.
pub fn handle_text(h: Handle) -> String {
    // SAFETY: GET_PROTOCOL, used immediately.
    match unsafe {
        bs::open_protocol::<DevicePath>(
            OpenProtocolParams {
                handle: h,
                agent: bs::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    } {
        Ok(dp) => dp_text(&dp),
        Err(_) => String::from("(no device path)"),
    }
}

/// Device path text of raw device path bytes.
pub fn bytes_text(b: &[u8]) -> String {
    dp_text(crate::dpath::as_dp(b))
}

fn var(name: &CStr16) -> Option<Vec<u8>> {
    let mut buf = [0u8; 256];
    runtime::get_variable(name, &VariableVendor::GLOBAL_VARIABLE, &mut buf)
        .ok()
        .map(|(d, _)| d.to_vec())
}

/// `SecureBoot`/`SetupMode` state, e.g. "on (user mode)".
pub fn secure_boot() -> String {
    let sb = var(cstr16!("SecureBoot")).and_then(|v| v.first().copied());
    let setup = var(cstr16!("SetupMode")).and_then(|v| v.first().copied());
    let mode = match setup {
        Some(1) => "setup mode",
        Some(0) => "user mode",
        _ => "mode unknown",
    };
    match sb {
        Some(1) => format!("on ({mode})"),
        Some(0) => format!("off ({mode})"),
        _ => format!("unsupported ({mode})"),
    }
}

fn config_table(guid: &uefi::Guid) -> Option<*const c_void> {
    system::with_config_table(|t| t.iter().find(|e| &e.guid == guid).map(|e| e.address))
}

/// # Safety
/// `addr..addr+len` must be readable memory (firmware tables are identity
/// mapped during boot services). Returns `None` if `addr` is zero or does not
/// fit in `usize` (e.g. >4 GiB table on ia32).
unsafe fn mem<'a>(addr: u64, len: usize) -> Option<&'a [u8]> {
    if addr == 0 {
        return None;
    }
    let ptr = usize::try_from(addr).ok()?;
    // SAFETY: per the function contract; `ptr` is non-zero.
    Some(unsafe { core::slice::from_raw_parts(ptr as *const u8, len) })
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Machine identification from SMBIOS (types 0, 1, 2).
fn smbios() -> Vec<String> {
    let mut out = Vec::new();
    let (table, max) = if let Some(p) = config_table(&ConfigTableEntry::SMBIOS3_GUID) {
        // SAFETY: the SMBIOS 3 entry point is 24 bytes.
        let Some(ep) = (unsafe { mem(p as u64, 24) }) else {
            return out;
        };
        if &ep[..5] != b"_SM3_" {
            return out;
        }
        (le64(ep, 0x10), le32(ep, 0x0C) as usize)
    } else if let Some(p) = config_table(&ConfigTableEntry::SMBIOS_GUID) {
        // SAFETY: the SMBIOS 2.1 entry point is 31 bytes.
        let Some(ep) = (unsafe { mem(p as u64, 31) }) else {
            return out;
        };
        if &ep[..4] != b"_SM_" {
            return out;
        }
        (u64::from(le32(ep, 0x18)), usize::from(le16(ep, 0x16)))
    } else {
        out.push("SMBIOS: not provided".into());
        return out;
    };
    let max = max.min(1 << 20);
    // SAFETY: the structure table spans `max` bytes per its entry point.
    let Some(t) = (unsafe { mem(table, max) }) else {
        return out;
    };
    let mut pos = 0;
    while pos + 4 <= t.len() {
        let ty = t[pos];
        let len = usize::from(t[pos + 1]);
        if len < 4 || pos + len > t.len() {
            break;
        }
        let fmt = &t[pos..pos + len];
        // Strings follow, terminated by a double NUL.
        let mut end = pos + len;
        while end + 1 < t.len() && !(t[end] == 0 && t[end + 1] == 0) {
            end += 1;
        }
        let strings: Vec<&[u8]> = t[pos + len..end].split(|&c| c == 0).collect();
        let s = |off: usize| -> String {
            let i = fmt.get(off).copied().unwrap_or(0) as usize;
            if i == 0 {
                return String::new();
            }
            strings
                .get(i - 1)
                .map(|b| String::from_utf8_lossy(b).trim().to_string())
                .unwrap_or_default()
        };
        match ty {
            0 => out.push(format!(
                "BIOS: vendor {:?}, version {:?}, date {:?}",
                s(4),
                s(5),
                s(8)
            )),
            1 => out.push(format!("system: {:?} {:?} version {:?}", s(4), s(5), s(6))),
            2 => out.push(format!("board: {:?} {:?}", s(4), s(5))),
            127 => break,
            _ => {}
        }
        pos = end + 2;
    }
    out
}

/// ACPI table signatures (from the XSDT).
fn acpi() -> String {
    let Some(p) = config_table(&ConfigTableEntry::ACPI2_GUID) else {
        return "ACPI: no 2.0 RSDP".into();
    };
    // SAFETY: the ACPI 2.0 RSDP is 36 bytes.
    let Some(rsdp) = (unsafe { mem(p as u64, 36) }) else {
        return "ACPI: invalid RSDP".into();
    };
    if &rsdp[..8] != b"RSD PTR " || rsdp[15] < 2 {
        return "ACPI: invalid RSDP".into();
    }
    let xsdt = le64(rsdp, 24);
    // SAFETY: an SDT header is 36 bytes; its length field bounds the table.
    let Some(hdr) = (unsafe { mem(xsdt, 36) }) else {
        return "ACPI: invalid XSDT".into();
    };
    let len = (le32(hdr, 4) as usize).min(64 << 10);
    if len < 36 {
        return "ACPI: invalid XSDT".into();
    }
    // SAFETY: as above.
    let Some(x) = (unsafe { mem(xsdt, len) }) else {
        return "ACPI: invalid XSDT".into();
    };
    let mut sigs = Vec::new();
    for o in (36..len).step_by(8) {
        if o + 8 > len {
            break;
        }
        let addr = le64(x, o);
        // SAFETY: each non-zero XSDT entry points at an SDT header.
        let Some(h) = (unsafe { mem(addr, 16) }) else {
            continue;
        };
        sigs.push(String::from_utf8_lossy(&h[..4]).into_owned());
    }
    format!(
        "ACPI: OEM {:?}, tables {}",
        String::from_utf8_lossy(&rsdp[9..15]).trim(),
        sigs.join(" ")
    )
}

fn memory() -> String {
    let Ok(map) = bs::memory_map(MemoryType::LOADER_DATA) else {
        return "memory map: unavailable".into();
    };
    let mut free = 0u64;
    let mut largest = 0u64;
    let mut total = 0u64;
    for d in map.entries() {
        let b = d.page_count.saturating_mul(4096);
        total = total.saturating_add(b);
        if d.ty == MemoryType::CONVENTIONAL {
            free = free.saturating_add(b);
            largest = largest.max(b);
        }
    }
    format!(
        "memory: {} MiB described, {} MiB free, largest free block {} MiB, {} entries",
        total >> 20,
        free >> 20,
        largest >> 20,
        map.entries().count()
    )
}

fn displays() -> Vec<String> {
    let mut out = Vec::new();
    for h in bs::find_handles::<GraphicsOutput>().unwrap_or_default() {
        // SAFETY: GET_PROTOCOL, read only.
        let Ok(g) = (unsafe {
            bs::open_protocol::<GraphicsOutput>(
                OpenProtocolParams {
                    handle: h,
                    agent: bs::image_handle(),
                    controller: None,
                },
                OpenProtocolAttributes::GetProtocol,
            )
        }) else {
            continue;
        };
        let (w, hgt) = g.current_mode_info().resolution();
        out.push(format!(
            "display: {w}x{hgt}, {} modes, {}",
            g.modes().count(),
            handle_text(h)
        ));
    }
    out
}

fn block_devices() -> Vec<String> {
    let mut out = Vec::new();
    for h in bs::find_handles::<BlockIO>().unwrap_or_default() {
        // SAFETY: GET_PROTOCOL, read only.
        let Ok(b) = (unsafe {
            bs::open_protocol::<BlockIO>(
                OpenProtocolParams {
                    handle: h,
                    agent: bs::image_handle(),
                    controller: None,
                },
                OpenProtocolAttributes::GetProtocol,
            )
        }) else {
            continue;
        };
        let m = b.media();
        let mut flags = String::new();
        for (on, f) in [
            (m.is_removable_media(), " removable"),
            (!m.is_media_present(), " no-media"),
            (m.is_logical_partition(), " partition"),
            (m.is_read_only(), " read-only"),
        ] {
            if on {
                flags.push_str(f);
            }
        }
        let size = m
            .last_block()
            .saturating_add(1)
            .saturating_mul(u64::from(m.block_size()));
        out.push(format!(
            "block: {} MiB, {}-byte blocks{flags}: {}",
            size >> 20,
            m.block_size(),
            handle_text(h)
        ));
    }
    out
}

fn this_image() -> String {
    let Ok(li) = bs::open_protocol_exclusive::<LoadedImage>(bs::image_handle()) else {
        return "image: unknown".into();
    };
    let path = li.file_path().map(dp_text).unwrap_or_default();
    let dev = li.device().map(handle_text).unwrap_or_default();
    let opts = li
        .load_options_as_bytes()
        .map(|b| b.len())
        .unwrap_or_default();
    let (base, size) = li.info();
    format!("image: {dev} {path}, loaded at {base:p} ({size} bytes), {opts} bytes of load options")
}

/// Logs the report.
pub fn log_environment() {
    let fw_rev = system::firmware_revision();
    let uefi_rev = system::uefi_revision();
    log::info!(
        "firmware: {} rev {}.{} (UEFI {}.{}), Secure Boot {}",
        system::firmware_vendor(),
        fw_rev >> 16,
        fw_rev & 0xffff,
        uefi_rev.major(),
        uefi_rev.minor(),
        secure_boot()
    );
    log::debug!("{}", this_image());
    for l in smbios() {
        log::debug!("{l}");
    }
    log::debug!("{}", memory());
    log::debug!("{}", acpi());
    let tables = system::with_config_table(|t| {
        t.iter()
            .map(|e| format!("{}", e.guid))
            .collect::<Vec<_>>()
            .join(" ")
    });
    log::debug!("configuration tables: {tables}");
    for l in displays() {
        log::debug!("{l}");
    }
    for l in block_devices() {
        log::debug!("{l}");
    }
    match var(cstr16!("BootCurrent")) {
        Some(v) if v.len() >= 2 => log::debug!("BootCurrent: Boot{:04X}", le16(&v, 0)),
        _ => log::debug!("BootCurrent: unknown"),
    }
}
