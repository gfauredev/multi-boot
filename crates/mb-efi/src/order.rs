//! Firmware disk order for Windows Setup.
//!
//! Windows numbers the firmware's disks (`multi(0)disk(0)rdisk(N)`) in the
//! order the firmware lists their `EFI_BLOCK_IO_PROTOCOL`. When Setup
//! cannot map its boot device to a disk (ours is a virtual CD it cannot
//! find again), it takes `rdisk(0)` as the system disk; if that is the
//! USB stick we booted from, Setup fails with "unable to create a new system
//! partition or locate an existing system partition". Booting from a real
//! DVD, the internal disks come first. So, before a Windows boot manager
//! starts, USB and removable whole disks are moved to the end of the list:
//! their `BlockIo` is uninstalled and installed again (the firmware appends
//! a newly installed interface to the protocol's list), with the same
//! interface, so every reader (our virtual CD included) keeps working.
//! Their partitions and file systems are disconnected and connected again.
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::c_void;

use uefi::Identify;
use uefi::boot::{self as bs, OpenProtocolAttributes, OpenProtocolParams};
use uefi::proto::media::block::BlockIO;
use uefi::{Handle, Status};

use crate::dpath;

struct Disk {
    handle: Handle,
    interface: *const c_void,
    fixed: bool,
    name: String,
}

fn whole_disks() -> Vec<Disk> {
    let mut disks = Vec::new();
    for handle in bs::find_handles::<BlockIO>().unwrap_or_default() {
        let Some(dp) = crate::boot::device_path_of(handle) else {
            continue;
        };
        if dpath::is_ours(&dp) {
            continue;
        }
        // SAFETY: GET_PROTOCOL, read immediately; the interface pointer
        // stays valid while the device exists.
        let Ok(sp) = (unsafe {
            bs::open_protocol::<BlockIO>(
                OpenProtocolParams {
                    handle,
                    agent: bs::image_handle(),
                    controller: None,
                },
                OpenProtocolAttributes::GetProtocol,
            )
        }) else {
            continue;
        };
        let Some(bio) = sp.get() else { continue };
        let m = bio.media();
        if m.is_logical_partition()
            || !m.is_media_present()
            || m.block_size() > 512 && m.is_removable_media()
        {
            // Partitions, empty drives, optical drives.
            continue;
        }
        let usb = dpath::is_usb(&dp);
        disks.push(Disk {
            handle,
            interface: core::ptr::from_ref(bio).cast(),
            fixed: !usb && !m.is_removable_media(),
            name: format!(
                "{}{} {} MiB",
                if usb { "USB" } else { "" },
                if m.is_removable_media() {
                    " removable"
                } else {
                    ""
                },
                m.last_block()
                    .saturating_add(1)
                    .saturating_mul(u64::from(m.block_size()))
                    >> 20
            ),
        });
    }
    disks
}

/// Moves USB and removable whole disks after the fixed ones in the
/// firmware's `BlockIo` list. Returns what it did, for the log.
pub fn fixed_disks_first() -> Vec<String> {
    let disks = whole_disks();
    let Some(first_fixed) = disks.iter().position(|d| d.fixed) else {
        return alloc::vec![String::from(
            "no fixed disk: firmware disk order left as is"
        )];
    };
    let mut log = Vec::new();
    // Only the removable ones listed before a fixed disk matter, but all
    // of them move, in order, to keep their relative order.
    if disks[..first_fixed].is_empty() {
        log.push(String::from("fixed disks already come first"));
        return log;
    }
    for d in disks.iter().filter(|d| !d.fixed) {
        // SAFETY: the interface currently installed on that handle.
        let r = unsafe { bs::uninstall_protocol_interface(d.handle, &BlockIO::GUID, d.interface) };
        if let Err(e) = r {
            log.push(format!("{}: BlockIo not moved ({:?})", d.name, e.status()));
            continue;
        }
        // SAFETY: the same interface, still owned by its driver.
        let r =
            unsafe { bs::install_protocol_interface(Some(d.handle), &BlockIO::GUID, d.interface) };
        match r {
            Ok(_) => {
                let c = bs::connect_controller(d.handle, &[], None, true);
                log.push(format!(
                    "{}: moved after the fixed disks{}",
                    d.name,
                    match c {
                        Ok(()) => String::new(),
                        Err(e) if e.status() == Status::NOT_FOUND => String::new(),
                        Err(e) => format!(" (reconnect: {:?})", e.status()),
                    }
                ));
            }
            Err(e) => log.push(format!("{}: BlockIo lost ({:?})", d.name, e.status())),
        }
    }
    log
}
