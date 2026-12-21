//! Secure Boot integration.
//!
//! With Secure Boot, the firmware only runs images signed by keys in its
//! `db`. multiboot is started by a Microsoft-signed **shim**, which verifies
//! it against the Machine Owner Key list (MOK, the user enrolls multiboot's
//! certificate once with MokManager). The ISOs' own loaders are then
//! started with the firmware's `LoadImage`, which checks them against `db`:
//! Microsoft-signed loaders (Windows `bootmgr`, distribution shims) pass.
//!
//! Two shim requirements:
//! - every image shim loads must carry an `.sbat` section (revocation
//!   metadata, see SBAT.md in the shim repository);
//! - the loader shim started must "participate": call the shim lock
//!   protocol's `Verify` before the OS exits boot services, otherwise shim
//!   halts the machine ("Bootloader has not verified loaded image").
use alloc::vec::Vec;

use uefi::boot::{self as bs, OpenProtocolAttributes, OpenProtocolParams};
use uefi::proto::unsafe_protocol;
use uefi_raw::Status;

const SBAT_TEXT: &str = concat!(
    "sbat,1,SBAT Version,sbat,1,https://github.com/rhboot/shim/blob/main/SBAT.md\n",
    "multiboot,1,multiboot,multiboot,",
    env!("CARGO_PKG_VERSION"),
    ",https://github.com/gfauredev/multi-boot\n"
);

const fn sbat_bytes() -> [u8; SBAT_TEXT.len()] {
    let src = SBAT_TEXT.as_bytes();
    let mut out = [0u8; SBAT_TEXT.len()];
    let mut i = 0;
    while i < src.len() {
        out[i] = src[i];
        i += 1;
    }
    out
}

/// SBAT metadata, in its own PE section as shim requires.
#[used]
#[unsafe(link_section = ".sbat")]
static SBAT: [u8; SBAT_TEXT.len()] = sbat_bytes();

/// shim's `Verify`. Not EFIAPI: shim declares its protocol functions
/// without an ABI attribute, so on x86_64 they take System V arguments
/// (RDI, RSI), as GRUB calls them; an MS-ABI call hands shim a garbage
/// buffer (page fault in its `read_header`).
#[cfg(target_arch = "x86_64")]
type VerifyFn = unsafe extern "sysv64" fn(buffer: *const u8, size: u32) -> Status;
#[cfg(not(target_arch = "x86_64"))]
type VerifyFn = unsafe extern "C" fn(buffer: *const u8, size: u32) -> Status;

/// shim's `SHIM_LOCK` protocol (only `Verify` is used).
#[repr(C)]
#[unsafe_protocol("605dab50-e046-4300-abb6-3dd810dd8b23")]
pub struct ShimLock {
    verify: VerifyFn,
    hash: usize,
    context: usize,
}

/// Whether multiboot was started by shim.
pub fn shim_present() -> bool {
    bs::get_handle_for_protocol::<ShimLock>().is_ok()
}

/// Asks shim to verify a loader image (which also records that we
/// participate in shim's verification chain). `None` without shim.
pub fn shim_verify(image: &[u8]) -> Option<Status> {
    let h = bs::get_handle_for_protocol::<ShimLock>().ok()?;
    // SAFETY: GET_PROTOCOL; the interface stays valid while shim is loaded,
    // which outlives this call.
    let p = unsafe {
        bs::open_protocol::<ShimLock>(
            OpenProtocolParams {
                handle: h,
                agent: bs::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
        .ok()?
    };
    let size = u32::try_from(image.len()).ok()?;
    let f = p.verify;
    // SAFETY: shim's Verify reads `size` bytes of `image`.
    Some(unsafe { f(image.as_ptr(), size) })
}

/// Keeps the SBAT static referenced (it must not be optimized out).
pub fn sbat() -> &'static [u8] {
    &SBAT
}

/// Reads a file from a firmware file system given its device path.
pub fn read_file(fs_dp: &[u8], path: &uefi::CStr16) -> Option<Vec<u8>> {
    use uefi::proto::media::file::{File, FileAttribute, FileMode};
    use uefi::proto::media::fs::SimpleFileSystem;
    let mut dp = crate::dpath::as_dp(fs_dp);
    let h = bs::locate_device_path::<SimpleFileSystem>(&mut dp).ok()?;
    let mut sfs = bs::open_protocol_exclusive::<SimpleFileSystem>(h).ok()?;
    let mut root = sfs.open_volume().ok()?;
    let f = root
        .open(path, FileMode::Read, FileAttribute::empty())
        .ok()?;
    let mut f = f.into_regular_file()?;
    let mut out = Vec::new();
    let mut buf = alloc::vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > 256 << 20 {
            return None;
        }
    }
    Some(out)
}
