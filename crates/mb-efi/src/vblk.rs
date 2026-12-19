//! Virtual block devices published to the firmware: the selected image as a
//! CD or disk, and (fallback) El Torito boot-image children.
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::ffi::c_void;

use mb_blockdev::BlockDevice;
use uefi::Handle;
use uefi::boot;
use uefi_raw::protocol::block::{BlockIoMedia, BlockIoProtocol, Lba};
use uefi_raw::protocol::device_path::DevicePathProtocol;
use uefi_raw::{Boolean, Status};

/// A block device shared between several virtual devices.
pub type Shared = Rc<RefCell<Box<dyn BlockDevice>>>;

/// Delegates to a [`Shared`] device.
pub struct SharedDev(pub Shared);

impl BlockDevice for SharedDev {
    fn block_size(&self) -> u32 {
        self.0.borrow().block_size()
    }
    fn num_blocks(&self) -> u64 {
        self.0.borrow().num_blocks()
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> mb_blockdev::Result<()> {
        self.0.borrow_mut().read_blocks(lba, buf)
    }
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> mb_blockdev::Result<()> {
        self.0.borrow_mut().write_blocks(lba, buf)
    }
    fn read_only(&self) -> bool {
        true
    }
}

#[repr(C)]
struct Instance {
    proto: BlockIoProtocol,
    media: BlockIoMedia,
    dev: Box<dyn BlockDevice>,
}

/// A published virtual device; uninstalled on drop.
pub struct VirtualBlockIo {
    inst: *mut Instance,
    pub handle: Handle,
    pub device_path: Vec<u8>,
}

unsafe extern "efiapi" fn reset(_this: *mut BlockIoProtocol, _ext: Boolean) -> Status {
    Status::SUCCESS
}

unsafe extern "efiapi" fn read_blocks(
    this: *const BlockIoProtocol,
    media_id: u32,
    lba: Lba,
    size: usize,
    buf: *mut c_void,
) -> Status {
    // SAFETY: `this` is the first field of a live `Instance` we allocated.
    let inst = unsafe { &mut *this.cast_mut().cast::<Instance>() };
    if media_id != inst.media.media_id {
        return Status::MEDIA_CHANGED;
    }
    if size == 0 {
        return Status::SUCCESS;
    }
    if buf.is_null() {
        return Status::INVALID_PARAMETER;
    }
    let bs = inst.media.block_size as usize;
    if !size.is_multiple_of(bs) {
        return Status::BAD_BUFFER_SIZE;
    }
    if lba > inst.media.last_block || (size / bs) as u64 > inst.media.last_block - lba + 1 {
        return Status::INVALID_PARAMETER;
    }
    // SAFETY: the caller provides `size` writable bytes at `buf`.
    let out = unsafe { core::slice::from_raw_parts_mut(buf.cast::<u8>(), size) };
    match inst.dev.read_blocks(lba, out) {
        Ok(()) => Status::SUCCESS,
        Err(e) => {
            log::warn!("virtual read lba {lba} size {size}: {e}");
            Status::DEVICE_ERROR
        }
    }
}

unsafe extern "efiapi" fn write_blocks(
    _this: *mut BlockIoProtocol,
    _media_id: u32,
    _lba: Lba,
    _size: usize,
    _buf: *const c_void,
) -> Status {
    Status::WRITE_PROTECTED
}

unsafe extern "efiapi" fn flush_blocks(_this: *mut BlockIoProtocol) -> Status {
    Status::SUCCESS
}

impl VirtualBlockIo {
    /// Publishes `dev` with `device_path` (raw, end node included) on a new handle.
    pub fn install(
        dev: Box<dyn BlockDevice>,
        device_path: Vec<u8>,
        logical_partition: bool,
    ) -> uefi::Result<Self> {
        let media = BlockIoMedia {
            media_id: 1,
            removable_media: Boolean::TRUE,
            media_present: Boolean::TRUE,
            logical_partition: Boolean::from(logical_partition),
            read_only: Boolean::TRUE,
            write_caching: Boolean::FALSE,
            block_size: dev.block_size(),
            io_align: 0,
            last_block: dev.num_blocks().saturating_sub(1),
            lowest_aligned_lba: 0,
            logical_blocks_per_physical_block: 1,
            optimal_transfer_length_granularity: 0,
        };
        let inst = Box::into_raw(Box::new(Instance {
            proto: BlockIoProtocol {
                revision: 0x0002_0031,
                media: core::ptr::null_mut(),
                reset,
                read_blocks,
                write_blocks,
                flush_blocks,
            },
            media,
            dev,
        }));
        // SAFETY: `inst` is live until `Drop` reclaims it after uninstalling.
        unsafe {
            (*inst).proto.media = &raw mut (*inst).media;
            let handle = boot::install_protocol_interface(
                None,
                &DevicePathProtocol::GUID,
                device_path.as_ptr().cast(),
            )?;
            if let Err(e) =
                boot::install_protocol_interface(Some(handle), &BlockIoProtocol::GUID, inst.cast())
            {
                let _ = boot::uninstall_protocol_interface(
                    handle,
                    &DevicePathProtocol::GUID,
                    device_path.as_ptr().cast(),
                );
                drop(Box::from_raw(inst));
                return Err(e);
            }
            Ok(VirtualBlockIo {
                inst,
                handle,
                device_path,
            })
        }
    }

    /// Lets the firmware bind its drivers (partition, FAT) to the device.
    pub fn connect(&self) {
        if let Err(e) = boot::connect_controller(self.handle, &[], None, true) {
            log::debug!("connect_controller: {e:?}");
        }
    }

    fn teardown(&mut self) -> bool {
        if self.inst.is_null() {
            return true;
        }
        let _ = boot::disconnect_controller(self.handle, None, None);
        // SAFETY: we installed exactly these interfaces on `handle`.
        unsafe {
            let a = boot::uninstall_protocol_interface(
                self.handle,
                &BlockIoProtocol::GUID,
                self.inst.cast(),
            );
            let b = boot::uninstall_protocol_interface(
                self.handle,
                &DevicePathProtocol::GUID,
                self.device_path.as_ptr().cast(),
            );
            let inst = core::mem::replace(&mut self.inst, core::ptr::null_mut());
            if a.is_ok() {
                drop(Box::from_raw(inst));
            } else {
                // Still referenced by the firmware: leak rather than free.
                log::warn!("could not uninstall virtual BlockIo; leaking it");
            }
            if b.is_err() {
                // Firmware still holds a pointer to `device_path`: leak the buffer.
                core::mem::forget(core::mem::take(&mut self.device_path));
                log::warn!("could not uninstall virtual DevicePath; leaking it");
            }
            a.is_ok()
        }
    }

    /// Uninstalls the virtual device; returns `false` if firmware kept a
    /// reference to its `BlockIo` interface (meaning backing resources must
    /// also be leaked).
    pub fn uninstall(mut self) -> bool {
        self.teardown()
    }
}

impl Drop for VirtualBlockIo {
    fn drop(&mut self) {
        let _ = self.teardown();
    }
}
