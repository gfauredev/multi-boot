//! Handoff strategies: what survives `ExitBootServices` so the booted OS
//! finds its medium.
use alloc::vec;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr::NonNull;

use mb_blockdev::BlockDevice;
use mb_gpt::{Guid, Table};
use uefi::boot::{self, AllocateType, MemoryType, OpenProtocolAttributes, OpenProtocolParams};
use uefi::proto::unsafe_protocol;
use uefi_raw::Status;
use uefi_raw::protocol::acpi::AcpiTableProtocol;
use uefi_raw::protocol::device_path::DevicePathProtocol;

use crate::disk::UefiDisk;

// ------------------------------------------------------------ partition window

/// Removes stale windows left by a previous boot (and repairs a damaged
/// GPT copy). Returns how many windows.
pub fn restore_table(disk: &mut UefiDisk) -> Result<usize, mb_gpt::Error> {
    let mut table = Table::read(disk)?;
    let n = table.remove_windows();
    let unparked = table.park_esp(false);
    if unparked && !disk.read_only() {
        log::info!("ESP type restored (parked for the last Windows Setup)");
    }
    if n > 0 || unparked || table.damaged() {
        if disk.read_only() {
            log::warn!(
                "the drive is write-protected: {n} stale partition window(s){}{} left as \
                 they are (they are removed at the next start with the drive writable)",
                if unparked { ", the parked ESP" } else { "" },
                if table.damaged() {
                    ", the damaged GPT copy"
                } else {
                    ""
                },
            );
            return Ok(0);
        }
        table.write(disk)?;
    }
    Ok(n)
}

/// Parks multiboot's ESP for a Windows Setup (see `Guid::ESP_PARKED`);
/// `restore_table` gives it its type back. Returns whether it changed.
pub fn park_esp(disk: &mut UefiDisk) -> Result<bool, mb_gpt::Error> {
    let mut table = Table::read(disk)?;
    let changed = table.park_esp(true);
    if changed {
        table.write(disk)?;
    }
    Ok(changed)
}

/// Adds a partition-table entry (GPT or MBR) covering `[offset, offset+len)`
/// of the disk.
pub fn add_window(
    disk: &mut UefiDisk,
    label: &str,
    offset: u64,
    len: u64,
    nonce: u64,
) -> Result<(), mb_gpt::Error> {
    if len == 0 {
        return Err(mb_gpt::Error::Invalid("empty partition window"));
    }
    let bs = u64::from(disk.block_size());
    let mut table = Table::read(disk)?;
    let first = offset / bs;
    let end = offset
        .checked_add(len)
        .ok_or(mb_gpt::Error::Invalid("partition window offset overflow"))?;
    let last = end.div_ceil(bs).saturating_sub(1);
    table.add_window(label, Guid::window(nonce, b"mbwindow"), first, last)?;
    table.write(disk)
}

/// Replaces any windows with these (a disk image's partitions).
pub fn add_windows(disk: &mut UefiDisk, specs: &[mb_gpt::WindowSpec]) -> Result<(), mb_gpt::Error> {
    let mut table = Table::read(disk)?;
    table.add_windows(specs)?;
    table.write(disk)
}

// ------------------------------------------------------------------- RAM disk

/// `EFI_RAM_DISK_PROTOCOL` (UEFI spec 13.20).
#[repr(C)]
#[unsafe_protocol("ab38a0df-6873-44a9-87e6-d4eb56148449")]
pub struct RamDiskProtocol {
    register: unsafe extern "efiapi" fn(
        base: u64,
        size: u64,
        ty: *const uefi_raw::Guid,
        parent: *const DevicePathProtocol,
        out: *mut *const DevicePathProtocol,
    ) -> Status,
    unregister: unsafe extern "efiapi" fn(dp: *const DevicePathProtocol) -> Status,
}

#[repr(transparent)]
#[unsafe_protocol(AcpiTableProtocol::GUID)]
pub struct AcpiTable(AcpiTableProtocol);

const VIRTUAL_DISK: uefi_raw::Guid = uefi_raw::guid!("77ab535a-45fc-624b-5560-f7b281d1f96e");
const VIRTUAL_CD: uefi_raw::Guid = uefi_raw::guid!("3d5abd30-4175-87ce-6d64-d2ade523c4bb");

pub fn has_ram_disk_protocol() -> bool {
    boot::get_handle_for_protocol::<RamDiskProtocol>().is_ok()
}
pub fn has_acpi_table_protocol() -> bool {
    boot::get_handle_for_protocol::<AcpiTable>().is_ok()
}

fn open<P: uefi::proto::ProtocolPointer + ?Sized>() -> uefi::Result<*mut P> {
    let h = boot::get_handle_for_protocol::<P>()?;
    // SAFETY: GET_PROTOCOL; firmware protocols outlive this application.
    let mut sp = unsafe {
        boot::open_protocol::<P>(
            OpenProtocolParams {
                handle: h,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )?
    };
    let p: *mut P = sp.get_mut().ok_or(Status::UNSUPPORTED)?;
    core::mem::forget(sp);
    Ok(p)
}

/// Reserved memory holding the image, published to the OS.
pub struct RamDisk {
    pub base: NonNull<u8>,
    pub pages: usize,
    registered: Option<*const DevicePathProtocol>,
    acpi_keys: Vec<usize>,
}

impl RamDisk {
    /// Allocates reserved memory (the OS must not reuse it) for `len` bytes.
    pub fn allocate(len: u64) -> uefi::Result<Self> {
        let pages = usize::try_from(len.div_ceil(4096)).map_err(|_| Status::OUT_OF_RESOURCES)?;
        // Ensure `pages * 4096` fits in `isize` (valid Rust slice length, e.g. on ia32).
        let bytes = pages.checked_mul(4096).ok_or(Status::OUT_OF_RESOURCES)?;
        if isize::try_from(bytes).is_err() {
            return Err(Status::OUT_OF_RESOURCES.into());
        }
        let base = boot::allocate_pages(AllocateType::AnyPages, MemoryType::RESERVED, pages)?;
        Ok(RamDisk {
            base,
            pages,
            registered: None,
            acpi_keys: Vec::new(),
        })
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: we own `pages` pages at `base`.
        unsafe { core::slice::from_raw_parts_mut(self.base.as_ptr(), self.pages * 4096) }
    }

    /// Publishes the RAM disk through the firmware's RAM disk protocol (which
    /// also installs the ACPI NFIT), or through our own NFIT + SSDT.
    pub fn publish(&mut self, cd: bool) -> uefi::Result<&'static str> {
        let size = (self.pages * 4096) as u64;
        let base = self.base.as_ptr() as u64;
        log::debug!(
            "RAM disk: {size} bytes at {base:#x}, type {}",
            if cd { "virtual CD" } else { "virtual disk" }
        );
        if let Ok(p) = open::<RamDiskProtocol>() {
            let ty = if cd { VIRTUAL_CD } else { VIRTUAL_DISK };
            let mut out: *const DevicePathProtocol = core::ptr::null();
            // SAFETY: valid protocol, arguments per spec.
            let st = unsafe { ((*p).register)(base, size, &ty, core::ptr::null(), &mut out) };
            if st.is_success() {
                self.registered = Some(out);
                if !out.is_null() {
                    // SAFETY: the firmware returned a valid device path.
                    let dp =
                        unsafe { uefi::proto::device_path::DevicePath::from_ffi_ptr(out.cast()) };
                    log::debug!("RAM disk device path: {}", crate::report::dp_text(dp));
                }
                return Ok("firmware RAM disk protocol");
            }
            log::warn!("RAM disk protocol Register failed: {st:?}; publishing NFIT ourselves");
        }
        let acpi = open::<AcpiTable>()?;
        let ty = if cd { VIRTUAL_CD } else { VIRTUAL_DISK };
        for table in [nfit(base, size, ty), ssdt_nvdimm_root()] {
            let mut key = 0usize;
            // SAFETY: valid protocol; the table is copied by the firmware.
            let st = unsafe {
                ((*acpi).0.install_acpi_table)(
                    &(*acpi).0,
                    table.as_ptr().cast::<c_void>(),
                    table.len(),
                    &mut key,
                )
            };
            if !st.is_success() {
                return Err(st.into());
            }
            log::debug!(
                "installed ACPI table {:?} (key {key})",
                core::str::from_utf8(&table[..4])
            );
            self.acpi_keys.push(key);
        }
        Ok("own ACPI NFIT + SSDT")
    }
}

impl Drop for RamDisk {
    fn drop(&mut self) {
        if let Some(dp) = self.registered.take()
            && let Ok(p) = open::<RamDiskProtocol>()
        {
            // SAFETY: unregistering what we registered.
            let _ = unsafe { ((*p).unregister)(dp) };
        }
        if !self.acpi_keys.is_empty()
            && let Ok(acpi) = open::<AcpiTable>()
        {
            for k in self.acpi_keys.drain(..) {
                // SAFETY: keys returned by install_acpi_table.
                let _ = unsafe { ((*acpi).0.uninstall_acpi_table)(&(*acpi).0, k) };
            }
        }
        // SAFETY: allocated by `allocate`.
        let _ = unsafe { boot::free_pages(self.base, self.pages) };
    }
}

fn acpi_header(sig: &[u8; 4], len: usize, revision: u8, table_id: &[u8; 8]) -> Vec<u8> {
    let mut t = vec![0u8; len];
    t[0..4].copy_from_slice(sig);
    t[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    t[8] = revision;
    t[10..16].copy_from_slice(b"MBOOT ");
    t[16..24].copy_from_slice(table_id);
    t[24..28].copy_from_slice(&1u32.to_le_bytes());
    t[28..32].copy_from_slice(b"MBRS");
    t[32..36].copy_from_slice(&1u32.to_le_bytes());
    t
}

fn fix_checksum(t: &mut [u8]) {
    t[9] = 0;
    let sum = t.iter().fold(0u8, |a, &b| a.wrapping_add(b));
    t[9] = 0u8.wrapping_sub(sum);
}

/// ACPI NFIT with one System Physical Address range of a virtual CD/disk type.
fn nfit(base: u64, size: u64, ty: uefi_raw::Guid) -> Vec<u8> {
    let mut t = acpi_header(b"NFIT", 40 + 56, 1, b"MBRAMDSK");
    let s = &mut t[40..];
    s[0..2].copy_from_slice(&0u16.to_le_bytes()); // SPA range structure
    s[2..4].copy_from_slice(&56u16.to_le_bytes());
    s[4..6].copy_from_slice(&1u16.to_le_bytes()); // range index
    s[16..32].copy_from_slice(&ty.to_bytes());
    s[32..40].copy_from_slice(&base.to_le_bytes());
    s[40..48].copy_from_slice(&size.to_le_bytes());
    s[48..56].copy_from_slice(&0x8u64.to_le_bytes()); // EFI_MEMORY_WB
    fix_checksum(&mut t);
    t
}

/// SSDT declaring the NVDIMM root device (`ACPI0012`) so the OS binds its
/// NFIT driver: `Scope(\_SB) { Device(NVDR) { Name(_HID, "ACPI0012") } }`.
fn ssdt_nvdimm_root() -> Vec<u8> {
    let aml: &[u8] = &[
        0x10, 0x1C, b'\\', b'_', b'S', b'B', b'_', // Scope(\_SB_), PkgLength 28
        0x5B, 0x82, 0x14, b'N', b'V', b'D', b'R', // Device(NVDR), PkgLength 20
        0x08, b'_', b'H', b'I', b'D', 0x0D, b'A', b'C', b'P', b'I', b'0', b'0', b'1', b'2', 0x00,
    ];
    let mut t = acpi_header(b"SSDT", 36 + aml.len(), 2, b"MBNVDR  ");
    t[36..].copy_from_slice(aml);
    fix_checksum(&mut t);
    t
}
